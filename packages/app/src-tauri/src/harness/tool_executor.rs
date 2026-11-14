//! L2 Tool Executor — 工具执行编排（W3.3 + A2-3 用户授权流程）
//!
//! 职责：对一批已完成的工具调用执行：
//! 1. 解析工具参数、提取待访问路径
//! 2. 通过 `check_authorization_with_session` 判断授权
//! 3. 直接执行 / emit `chat:tool-auth-request` 等待前端弹窗 / 拒绝
//! 4. 收集 tool_use + tool_result 的 ContentBlock，emit `chat:tool-result`
//!
//! **A2-3 变更**：
//! - `execute_tool_round` 现在接收 `PathAuthSession`（会话级分层授权记忆，#11：
//!   精确路径/目录/工具三档 grant）和 `whitelist_config`（白名单配置）。
//! - 当工具授权等级为 `PathWhitelist` 或 `Confirm` 且不在白名单 / 会话已授权
//!   集合内时，emit `chat:tool-auth-request` 事件，前端弹窗后通过
//!   `chat:tool-auth-response` 事件回传结果，Rust 侧用 oneshot 通道匹配
//!   request_id 并阻塞等待。
//! - 用户拒绝时，工具结果被写为「拒绝授权」错误（is_error=true），
//!   LLM 收到后可在下一轮调整策略。
//!
//! 设计取舍：
//! - oneshot 通道用 `Arc<Mutex<HashMap<String, oneshot::Sender<ToolAuthResponse>>>>`
//!   全局注册表（在 `ToolAuthRegistry` 中），这样 `chat:tool-auth-response`
//!   事件监听器（独立 task）能按 `request_id` 找到对应 sender 并 send。
//! - 监听器在 `ToolAuthRegistry::install_listener()` 中用 `tauri::Builder::on_page_load`
//!   或在 `lib.rs::run()` 注册。这里选择后者（独立模块 `auth_responder`），
//!   确保只有一份全局监听。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sqlx::SqlitePool;
use tauri::{AppHandle, Manager};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::db::models::{HookConfig, HookPoint};
use crate::db::repo;
use crate::error::AppError;
use crate::harness::authority::{
    check_authorization_with_session, AuthorizationDecision, PathAuthSession, PathWhitelistConfig,
};
use crate::harness::hooks::{has_actions, run_hooks};
use crate::harness::mcp::client::ToolOutput;
use crate::harness::mcp::manager::{is_transport_down_error, transport_down_message};
use crate::harness::mcp::screen::channel as screen_channel;
use crate::harness::mcp::{AuthorizationLevel, McpRegistry, McpServerManager, ToolContext};
pub use crate::harness::oneshot_registry::ToolAuthRegistry;
use crate::infra::protocol::{
    AuthScope, ChatToolResultPayload, ContentBlock, PendingRequestCancelPayload, ToolAuthPath,
    ToolAuthRequestPayload, ToolAuthResponse,
};
use base64::Engine as _;

/// 工具执行编排（A2-3 升级版）
///
/// 与旧版的差异：
/// - 新增参数 `auth_registry: &ToolAuthRegistry`、`session: &PathAuthSession`、
///   `whitelist: &PathWhitelistConfig`、`cancel: &CancellationToken`、
///   `tool_ctx` / `asst_msg_id`（tool_ctx 提供 conv_id/agent_id/project_id/pool，
///   供 emit auth request 携带对话上下文 + 透传给 `dispatch` → `execute_with_context`）。
/// - 工具执行前先做授权判断；如果需要确认则 emit + 阻塞等待前端响应。
///
/// 返回 `tool_result_blocks`（每个已完成工具调用对应一个 ToolResult，emit `chat:tool-result`）。
/// tool_use blocks 由调用方（loop_engine）从 completed_calls 自行组装，消除重复来源。
#[allow(clippy::too_many_arguments)]
/// 调用工具并把 `AppResult<ToolOutput>` 统一转成 `Result<ToolOutput, String>`
///（execute_tool_round 内部「允许执行」与「用户授权后执行」两路的共用入口，含 panic 兜底）。
///
/// ② 断线懒重启（2026-09-11）：外部 server 工具撞上「传输已断开」类错误时，
/// 按 server 节流重启一次并重试本次调用；重试仍失败/节流内/重启失败给
/// 家族前缀三段式错误（见 [`transport_down_message`]）。
async fn invoke_tool(
    server_manager: Option<&Arc<McpServerManager>>,
    registry: &McpRegistry,
    name: &str,
    args: &str,
    ctx: &ToolContext,
) -> Result<ToolOutput, String> {
    // 批次④ 步骤 2（§4.2 purpose + B7 写操作避让）：通道 Active 且本会话附着时——
    // ① 家族工具执行前刷新「正在做什么」（当前回合用户指令摘要，HUD 使用者块）；
    // ② 写件执行期间登记 write_in_flight → HUD 收缩角部微条让路。包边覆盖执行
    // 全程（含 gate 排队/human park——排队期间收缩同样是给用户让路）；RAII
    // guard 取消安全（abort 丢弃 future 时 Drop 仍运行，计数不泄漏）。
    let screen_attached = screen_channel::SCREEN_TOOLS.contains(&name)
        && screen_channel::global().is_active_and_attached(&ctx.conv_id);
    if screen_attached {
        screen_channel::refresh_purpose(ctx).await;
    }
    let _write_bracket = (screen_attached && screen_channel::WRITE_TOOLS.contains(&name))
        .then(screen_channel::WriteBracket::enter);
    match registry.dispatch_catch_panic(name, args, ctx).await {
        Ok(out) => Ok(out),
        Err(e) => {
            let raw = e.to_string();
            // ② 懒重启：只对「确定性断开」生效（管道断/通道关/HTTP 连不上/404
            // session 失效），超时不算——慢 ≠ 死，重启重试只会再等一遍。
            // server_config_id 取自 registry 内的工具实例（ExternalToolProxy）；
            // 重启后 start_server 会用同名工具重注册，重试 dispatch 拿到的
            // 已是新传输上的新 proxy。
            if let Some(mgr) = server_manager {
                let server_meta = registry.get(name).await.and_then(|t| {
                    t.server_config_id().map(|sid| {
                        (
                            sid.to_string(),
                            t.server_display_name().unwrap_or(sid).to_string(),
                        )
                    })
                });
                if let Some((sid, server_name)) = server_meta {
                    if is_transport_down_error(&raw) {
                        return match mgr.lazy_restart(&sid, registry).await {
                            Ok(true) => {
                                tracing::info!(
                                    target: "ice_paw.mcp",
                                    tool = %name, server = %server_name,
                                    "传输断开已懒重启，重试本次调用"
                                );
                                match registry.dispatch_catch_panic(name, args, ctx).await {
                                    Ok(out) => Ok(out),
                                    Err(e2) => {
                                        Err(transport_down_message(&server_name, &e2.to_string()))
                                    }
                                }
                            }
                            // 节流窗口内已有一次重启（没救活）——直接给家族错误
                            Ok(false) => Err(transport_down_message(&server_name, &raw)),
                            // 重启失败（server 真起不来了 / 已禁用）——如实披露
                            Err(re) => Err(transport_down_message(
                                &server_name,
                                &format!("{raw}；自动重连失败: {re}"),
                            )),
                        };
                    }
                }
            }
            Err(raw)
        }
    }
}

// 11 个参数均为单次工具轮次的独立输入（8/11 来自 loop context，3 个本轮局部），
// 且仅 1 个调用点（loop_engine::stream_loop_inner）。彻底收敛需把 loop context 整体
// 传入，属跨层耦合的架构决策，不在 clippy 清理范围；此处显式 allow + 注明。
// `ev` 为 session-events 的 turn 上下文（tool_execution 事件归属用，Phase 0）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_tool_round(
    emitter: &dyn crate::harness::r#loop::emitter::LoopEmitter,
    tool_app: Option<&AppHandle>,
    registry: &McpRegistry,
    auth_registry: &ToolAuthRegistry,
    session: &PathAuthSession,
    whitelist: &PathWhitelistConfig,
    completed_calls: &[(String, String, String)],
    tool_ctx: &ToolContext,
    asst_msg_id: &str,
    ev: &crate::harness::event_log::EventCtx,
    cancel: &crate::harness::chat_state::CancellationToken,
    hooks: &HookConfig,
) -> crate::error::AppResult<Vec<ContentBlock>> {
    let mut tool_result_blocks: Vec<ContentBlock> = Vec::new();

    // 扩展 tool_ctx：注入 app_handle + proposal_registry（propose_config_change 等工具需要）
    // + turn_id（update_plan 等在工具执行点落 session-event 的工具需要——事件归组）
    let mut enriched_ctx = tool_ctx.clone();
    // S6：app_handle / proposal_registry 仅在真 Tauri 运行时（tool_app=Some）注入；
    // 测试（None）时依赖它们的工具（proposal / delegate）走既有「需要 App 上下文」降级。
    enriched_ctx.app_handle = tool_app.cloned();
    enriched_ctx.cancel = Some(cancel.clone());
    enriched_ctx.turn_id = Some(ev.turn_id.clone());
    enriched_ctx.proposal_registry = tool_app.and_then(|app| {
        app.try_state::<crate::harness::proposal_registry::ProposalRegistry>()
            .map(
                |s: tauri::State<'_, crate::harness::proposal_registry::ProposalRegistry>| {
                    s.inner().clone()
                },
            )
    });
    // ② 懒重启：外部 server 传输断开时按 server 重启（测试态 tool_app=None 跳过——
    // 与 proposal_registry 同模式，S6）
    let server_manager: Option<Arc<McpServerManager>> = tool_app.and_then(|app| {
        app.try_state::<Arc<McpServerManager>>()
            .map(|s: tauri::State<'_, Arc<McpServerManager>>| s.inner().clone())
    });

    // agent workspace 内的文件免授权（workspace 是 agent 的信任领地，
    // agent 读写自己 workspace 内的文件不需弹窗确认）。workspace 由 loop_engine
    // 解析后放进 tool_ctx，这里直接复用，避免重复查库。
    let workspace = tool_ctx.workspace.as_ref().map(PathBuf::from);

    for (tc_id, tc_name, tc_args) in completed_calls {
        // 每轮注入本轮 tool_use id（delegate 的 delegation-started 事件携带，
        // 前端按卡绑定子会话——多卡并行时精确跳转）。借用随轮重建。
        enriched_ctx.tool_use_id = Some(tc_id.clone());
        let tool_ctx = &enriched_ctx;
        let tool_start = std::time::Instant::now();
        let started_at = now_sql();
        // 1. 对每条路径分别核对工作区、白名单与会话授权，全部覆盖才能免弹窗。
        // copy/move 的来源已授权不代表目标也获授权；审批展示首个真正未授权的路径。
        let ToolAuthInspection {
            decision,
            paths,
            directory_path,
        } = inspect_tool_for_auth(registry, tc_name, tc_args, &workspace, whitelist, session).await;

        // Confirm 级工具若声明了 auth_reason（如截屏「画面将发送给模型服务商」），
        // 替换通用 reason 展示在审批卡上——用户点「允许」前必须知道数据去向。
        let mut decision = decision;
        if let AuthorizationDecision::Confirm {
            reason, tool_name, ..
        } = &mut decision
        {
            if let Some(custom) = registry.get(tool_name).await.and_then(|t| t.auth_reason()) {
                *reason = custom;
            }
        }

        // 批次④ 步骤 1：屏幕通道授权短路（§4.11）——通道 Active 且本会话已附着
        // 时，computer-use 家族工具的 Confirm 上收为 Allow（用户开启通道/批准
        // 加入的动作即知情同意）。只吃 Confirm，不碰 Deny（显式拒绝不被越权）。
        let decision = screen_channel::short_circuit(decision, tc_name, &tool_ctx.conv_id);

        // ③ 会话级 server 信任（#11 第四档，2026-09-11）：Confirm 级外部工具，
        // 所属 server 已被本会话「此 Server」档覆盖 → 放行。UE 类大工具集
        // 一次批准全会话免问（否则 30 个工具要点 30 次卡）。内置工具无
        // server_config_id 不沾光——server 信任只覆盖它自己的工具。
        let decision = match decision {
            AuthorizationDecision::Confirm { .. } => {
                let sid = registry
                    .get(tc_name)
                    .await
                    .and_then(|t| t.server_config_id().map(|s| s.to_string()));
                match sid {
                    Some(sid) if session.is_server_authorized(&sid).await => {
                        tracing::info!(
                            target: "ice_paw.tool_auth",
                            tool = %tc_name, server_id = %sid,
                            "会话级 server 信任放行"
                        );
                        AuthorizationDecision::Allow
                    }
                    _ => decision,
                }
            }
            _ => decision,
        };

        // ④ 会话级全自动开关（migration 58，2026-09-29 用户拍板「会话级含委派」）：
        // 开启会话的 Confirm 直接放行（等效用户逐次点允许）。例外：屏幕共享入口
        // request_screen_session 不沾光——Confirm 是它的存在意义（通道授权体系
        // 独立，Off 提议制 2026-09-24 拍板），全自动不越界到「看我的屏幕」。
        let decision = match decision {
            AuthorizationDecision::Confirm { .. } if tc_name != "request_screen_session" => {
                if crate::harness::auto_approve::global()
                    .is_on(&tool_ctx.conv_id)
                    .await
                {
                    tracing::info!(
                        target: "ice_paw.tool_auth",
                        tool = %tc_name,
                        "会话级全自动开关放行"
                    );
                    AuthorizationDecision::Allow
                } else {
                    decision
                }
            }
            _ => decision,
        };

        // 2. 根据决策执行
        let final_result: Result<ToolOutput, String> = match decision {
            AuthorizationDecision::Allow => {
                invoke_tool(
                    server_manager.as_ref(),
                    registry,
                    tc_name,
                    tc_args,
                    tool_ctx,
                )
                .await
            }
            AuthorizationDecision::Confirm {
                request_id,
                tool_name,
                file_path,
                arguments,
                reason,
            } => {
                // 2a. 注册 oneshot receiver
                let rx = auth_registry.register(request_id.clone()).await;
                // 2b. emit 事件给前端（server_name：外部 server 工具带出——
                // 前端据此展示「此 Server（本会话）」第三档，2026-09-11 ③）
                let server_name = registry
                    .get(&tool_name)
                    .await
                    .and_then(|t| t.server_display_name().map(|s| s.to_string()));
                let payload = ToolAuthRequestPayload {
                    request_id: request_id.clone(),
                    tool_use_id: tc_id.clone(),
                    tool_name: tool_name.clone(),
                    file_path: file_path.clone(),
                    paths: paths.clone(),
                    directory_path: directory_path.clone(),
                    arguments: arguments.clone(),
                    conversation_id: tool_ctx.conv_id.clone(),
                    message_id: asst_msg_id.to_string(),
                    reason: reason.clone(),
                    server_name,
                };
                let emit_result = serde_json::to_value(&payload)
                    .map_err(|e| AppError::Internal(format!("payload 序列化失败: {e}")))
                    .map(|v| {
                        emitter.emit("chat:tool-auth-request", v);
                    });
                if let Err(e) = emit_result {
                    // emit 失败：清理 receiver，视为拒绝
                    let _ = auth_registry.take(&request_id).await;
                    Err(format!("无法通知前端授权弹窗：{}", e))
                } else {
                    tracing::info!(
                        target: "ice_paw.tool_auth",
                        conversation_id = %tool_ctx.conv_id,
                        paths = ?paths,
                        directory_path = ?directory_path,
                        "已发送授权请求: tool={} path={} request_id={}",
                        tool_name,
                        file_path,
                        request_id,
                    );
                    // 2c. 等待响应（带取消支持 + 2 分钟超时防止永久挂起——
                    //     用户不在时快速超时释放会话，见 wait_for_auth_response）
                    let outcome = wait_for_auth_response(
                        rx,
                        cancel,
                        &request_id,
                        auth_registry,
                        emitter,
                        &tool_ctx.conv_id,
                    )
                    .await;
                    match outcome {
                        Some(resp) if resp.allowed => {
                            // 用户允许：按所选范围入会话级分层授权（#11），然后执行
                            match resp.scope {
                                AuthScope::Once => {
                                    session.mark_authorized(&file_path).await;
                                }
                                AuthScope::ThisTool => {
                                    session.mark_tool_authorized(&tool_name).await;
                                }
                                // server 档（③ 2026-09-11）：整 server 本会话免问
                                // （UE 类大工具集的批量信任）。按工具所属 server
                                // 入账；非外部工具（无 server id）退化为工具档。
                                AuthScope::ThisServer => {
                                    match registry
                                        .get(&tool_name)
                                        .await
                                        .and_then(|t| t.server_config_id().map(|s| s.to_string()))
                                    {
                                        Some(sid) => session.mark_server_authorized(&sid).await,
                                        None => session.mark_tool_authorized(&tool_name).await,
                                    }
                                }
                                AuthScope::ThisDir => match &directory_path {
                                    Some(dir) => session.mark_dir_authorized(dir).await,
                                    // 无路径工具保留既有退化；路径无法解析时不能扩成整个工具。
                                    None if file_path.is_empty() && paths.is_empty() => {
                                        session.mark_tool_authorized(&tool_name).await;
                                    }
                                    None => {}
                                },
                            }
                            tracing::info!(
                                target: "ice_paw.tool_auth",
                                request_id = %request_id,
                                directory_path = ?directory_path,
                                "用户允许工具调用: tool={} path={} scope={:?}",
                                tool_name,
                                file_path,
                                resp.scope,
                            );
                            // 批次④ 步骤 1：屏幕通道「首用加入即附着」（§4.1 B5）——
                            // 通道 Active + 本会话未附着 + 家族工具获批 → 附着，
                            // 本会话后续免卡。附着只发生在用户刚点过允许之后
                            //（每条附着路径都以一次用户点击为前提，无静默附着）；
                            // delegate 子会话同路径逐个点头。
                            if screen_channel::SCREEN_TOOLS.contains(&tc_name.as_str()) {
                                let ch = screen_channel::global();
                                if ch.is_active() && !ch.is_attached(&tool_ctx.conv_id) {
                                    let info = screen_channel::attach_info_from_db(
                                        &tool_ctx.pool,
                                        &tool_ctx.agent_id,
                                        &tool_ctx.conv_id,
                                    )
                                    .await;
                                    if ch.attach_if_active(&tool_ctx.conv_id, info.clone()) {
                                        tracing::info!(
                                            target: "ice_paw.screen_channel",
                                            conv = %tool_ctx.conv_id, agent = %info.agent_name,
                                            "会话首用批准后加入屏幕通道"
                                        );
                                        if let Some(app) = tool_app {
                                            screen_channel::emit_state(app);
                                        }
                                    }
                                }
                            }
                            invoke_tool(
                                server_manager.as_ref(),
                                registry,
                                tc_name,
                                tc_args,
                                tool_ctx,
                            )
                            .await
                        }
                        Some(_) => {
                            // 用户拒绝：写工具结果为拒绝错误
                            tracing::info!(
                                target: "ice_paw.tool_auth",
                                request_id = %request_id,
                                "用户拒绝工具调用: tool={} path={}",
                                tool_name,
                                file_path,
                            );
                            Err(format!(
                                "用户拒绝了工具 '{}' 的调用（路径：{}）",
                                tool_name, file_path
                            ))
                        }
                        None => {
                            // 取消 / 超时：写工具结果为取消错误
                            tracing::warn!(
                                target: "ice_paw.tool_auth",
                                "授权请求被取消或超时: request_id={}",
                                request_id,
                            );
                            Err("授权请求被取消或超时".to_string())
                        }
                    }
                }
            }
            AuthorizationDecision::Deny { reason } => {
                tracing::warn!(
                    target: "ice_paw.tool_auth",
                    "工具被永久拒绝: tool={} reason={}",
                    tc_name,
                    reason,
                );
                Err(reason)
            }
        };

        // 全局输出治理（2026-09-12 UE5 实案）：① 文本内嵌 base64 图提取成真图，
        // 走下方门②视觉统一适配（视觉 agent 注入 Image 块模型直读、非视觉代读）——
        // 外部 server 把截图 base64 塞在 JSON 文本里返回，对模型是无用文本且实测
        // 单次 1.75MB ≈ 125 万 token，回合中途追加后下一次 LLM 调用直接上下文超长
        // （预算/裁剪只在回合起点跑）；② 剩余文本 256KB 兜底截断。审计表 /
        // session 事件 / chat:tool-result / blocks 全走治理后的值（下游零重复治理）。
        let mut extracted_images: Vec<(Vec<u8>, String)> = Vec::new();
        let final_result = final_result
            .map(|mut out| {
                extracted_images = extract_embedded_images(&mut out.text);
                out.text = cap_tool_output_text(out.text);
                out
            })
            .map_err(cap_tool_output_text);

        // 3. emit tool-result + 收集 blocks
        let duration_ms = tool_start.elapsed().as_millis() as u64;
        let finished_at = now_sql();

        // 审计：写入 tool_calls 表（失败仅 warn，不影响主流程）。
        // 副作用——表一旦有数据，list_recent_tool_names 不再返回空 →
        // 工具打分的「历史权重」维度从此真正生效（见 scoring.rs）。
        let (audit_is_error, audit_result) = match &final_result {
            Ok(out) => (false, out.text.as_str()),
            Err(e) => (true, e.as_str()),
        };
        let tool_call_id = Uuid::new_v4().to_string();
        if let Err(e) = repo::tool_call::create(
            &tool_ctx.pool,
            &tool_call_id,
            asst_msg_id,
            tc_name,
            tc_args,
            Some(audit_result),
            audit_is_error,
            duration_ms,
            &started_at,
            &finished_at,
        )
        .await
        {
            tracing::warn!(
                target: "ice_paw.tool_audit",
                "写入 tool_calls 审计失败（忽略）: tool={} err={}",
                tc_name,
                e
            );
        }
        // session-events（Phase 0）：tool_execution 事件镜像同一审计事实
        //（同 id / 同截断策略），warn-only inline await，不阻断工具循环。
        crate::harness::event_log::log_tool_execution(
            &tool_ctx.pool,
            ev,
            asst_msg_id,
            &tool_call_id,
            Some(tc_id),
            tc_name,
            tc_args,
            Some(audit_result),
            audit_is_error,
            duration_ms,
        )
        .await;

        match final_result {
            Ok(out) => {
                let text_for_emit = out.text.clone();
                tool_result_blocks.push(ContentBlock::ToolResult {
                    tool_use_id: tc_id.clone(),
                    content: out.text,
                    is_error: Some(false),
                });
                // live 图片随事件（2026-10-26：chat:tool-result 附图——前端工具行
                // 展开在轮末落库前就能看到图；收集与下方 Image push 同步）
                let mut emit_images: Vec<crate::infra::protocol::ToolResultImagePayload> =
                    Vec::new();
                // 门②（事2）：工具回传图 → 按 agent「有效视觉能力」统一适配。
                // 图源两路：工具原生 image_png + 文本内嵌 base64 提取图（2026-09-12
                // UE5 实案扩充——外部 server 把截图 base64 塞在 JSON 文本里返回）。
                // 有效视觉 → 编码 base64 Image 块注入（模型直读；Anthropic/GLM tool_result
                //   原生支持 image block，OpenAI 适配层把 Image 拆为紧邻 role="user"
                //   image_url）。非视觉 → 走多级凭据代读成文本，追加到本 ToolResult 的
                //   content（绝不向非视觉模型塞 Image → 400 / "看不到"）。
                let mut tool_images: Vec<(Vec<u8>, String)> = Vec::new();
                if let Some(png) = out.image_png {
                    tool_images.push((png, "image/png".to_string()));
                }
                tool_images.extend(extracted_images);
                if !tool_images.is_empty() {
                    let agent_opt = repo::agent::get_by_id(&tool_ctx.pool, &tool_ctx.agent_id)
                        .await
                        .map_err(|e| {
                            tracing::warn!(
                                target: "ice_paw.tool_image",
                                err = %e,
                                "取 agent 失败，按非视觉处理（代读/剥离）"
                            );
                            e
                        })
                        .ok();
                    let eff_vision = agent_opt
                        .as_ref()
                        .map(|a| {
                            crate::harness::provider::effective_supports_vision(
                                a.supports_vision,
                                &a.provider,
                                &a.model,
                            )
                        })
                        .unwrap_or(false);

                    if eff_vision {
                        for (bytes, media_type) in tool_images {
                            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            tool_result_blocks.push(ContentBlock::Image {
                                data: data.clone(),
                                media_type: media_type.clone(),
                            });
                            emit_images.push(
                                crate::infra::protocol::ToolResultImagePayload { data, media_type },
                            );
                            tracing::info!(
                                target: "ice_paw.tool_image",
                                tool = %tc_name,
                                bytes = bytes.len(),
                                "工具回传图片，已注入 Image 块给视觉 agent"
                            );
                        }
                    } else {
                        // 非视觉：复用统一适配（两档制第二档——平台视觉配置链代读）。
                        // app_handle 经 ToolContext 通道（profile 引用链解 Stronghold 用）。
                        let candidates = crate::harness::modal::gather_vision_candidates(
                            tool_ctx.app_handle.as_ref(),
                            &tool_ctx.pool,
                        )
                        .await;
                        for (bytes, media_type) in tool_images {
                            let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                            let tmp = vec![ContentBlock::image(data.clone(), media_type.clone())];
                            let outcome = crate::harness::modal::adapt_blocks_for_vision(
                                &tmp,
                                false,
                                &candidates,
                                None,
                                Some(&tool_ctx.pool),
                            )
                            .await;
                            // session-events：工具返图的投影期适配入日志（stage=tool_image，
                            // OCR 全文随 items 落库）。视觉直通分支不记——注入的 Image 块
                            // 已由 tool_result_message 事件镜像。逐图一事件（每次代读是
                            // 独立 OCR 调用，粒度对齐调用事实）。
                            crate::harness::event_log::log_modal_adapted(
                                &tool_ctx.pool,
                                ev,
                                &crate::harness::event_log::ModalAdaptedPayload {
                                    v: 1,
                                    stage: "tool_image".into(),
                                    mode: if outcome.ocr_replaced > 0 {
                                        "ocr_substitute".into()
                                    } else {
                                        "strip_with_hint".into()
                                    },
                                    items: outcome.items.clone(),
                                },
                            )
                            .await;
                            // 适配产出的文本（代读文本或诚实提示）追加到本 ToolResult content。
                            let extra: String = outcome
                                .blocks
                                .iter()
                                .filter_map(|b| b.as_text().map(|s| s.to_string()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !extra.is_empty() {
                                if let Some(ContentBlock::ToolResult { content, .. }) =
                                    tool_result_blocks.last_mut()
                                {
                                    content.push_str("\n\n[工具回传图片，当前模型无视觉能力，");
                                    content.push_str(if outcome.ocr_replaced > 0 {
                                        "经视觉凭据代读为文本]\n"
                                    } else if outcome.drop_reason.is_some() {
                                        // 有凭据但调用失败（敏感拒/限流/key 错/网络）——具体原因在下方诚实提示
                                        "视觉凭据代读失败]\n"
                                    } else {
                                        // 无凭据或 base64 损坏（未发起有效调用）
                                        "且无可用视觉凭据代读]\n"
                                    });
                                    content.push_str(&extra);
                                }
                            }
                            // 2026-10-26：Image 块仍然 push（落库给前端展示——用户实案：
                            // 非视觉 agent 的 view_image/show_image 只出单行文本、图不展示。
                            // 给用户看的图不依赖 agent 视觉能力）。LLM 侧由 loop_engine
                            // 阶段 G 按 eff_vision 剥离（下轮请求不含 Image，代读文本已
                            // 在 content 里——模型语义不丢，仅不重发图字节）。
                            tool_result_blocks.push(ContentBlock::Image {
                                data: data.clone(),
                                media_type: media_type.clone(),
                            });
                            emit_images.push(
                                crate::infra::protocol::ToolResultImagePayload { data, media_type },
                            );
                            tracing::info!(
                                target: "ice_paw.tool_image",
                                tool = %tc_name,
                                ocr_replaced = outcome.ocr_replaced,
                                "工具回传图片，非视觉 agent 已代读（Image 块仅落库供前端展示，LLM 侧由阶段 G 剥离）"
                            );
                        }
                    }
                }
                // chat:tool-result（2026-10-26 从分支首挪到图片处理后——携带 live 图；
                // 视觉/非视觉都带，与落库 blocks 同源）
                crate::harness::r#loop::emitter::emit_ser(
                    emitter,
                    "chat:tool-result",
                    &ChatToolResultPayload {
                        conversation_id: tool_ctx.conv_id.clone(),
                        message_id: asst_msg_id.to_string(),
                        tool_use_id: tc_id.clone(),
                        content: text_for_emit,
                        is_error: false,
                        duration_ms,
                        images: if emit_images.is_empty() {
                            None
                        } else {
                            Some(emit_images)
                        },
                    },
                );
            }
            Err(err_content) => {
                crate::harness::r#loop::emitter::emit_ser(
                    emitter,
                    "chat:tool-result",
                    &ChatToolResultPayload {
                        conversation_id: tool_ctx.conv_id.clone(),
                        message_id: asst_msg_id.to_string(),
                        tool_use_id: tc_id.clone(),
                        content: err_content.clone(),
                        is_error: true,
                        duration_ms,
                        images: None,
                    },
                );
                tool_result_blocks.push(ContentBlock::ToolResult {
                    tool_use_id: tc_id.clone(),
                    content: err_content,
                    is_error: Some(true),
                });
            }
        }

        // === Hook: AfterTool（每次工具执行后；Log/CallTool，失败仅 warn 不中断）===
        if has_actions(hooks, HookPoint::AfterTool) {
            if let Err(e) = run_hooks(HookPoint::AfterTool, hooks, tool_ctx, registry).await {
                tracing::warn!(
                    target: "ice_paw.hooks",
                    "AfterTool 钩子执行失败（忽略）: tool={} err={}",
                    tc_name,
                    e
                );
            }
        }
    }

    Ok(tool_result_blocks)
}

// ===========================================================================
// 工具输出全局治理（2026-09-12 UE5 实案）：外部 server 可能把截图 base64 塞在
// JSON 文本里返回（实测 call_tool 单次 1.75MB ≈ 125 万 token）——回合中途追加进
// 上下文，下一次 LLM 调用直接上下文超长（Pipeline 预算/裁剪只在回合起点跑）。
// 治理双闸：① 提取——文本内嵌 base64 图识别为真图走门②视觉通路（视觉 agent
// 注入 Image 块模型直读、非视觉代读）；② 上限——剩余文本兜底截断（内置工具
// 各有更紧的自查，本闸只兜「忘了自查 / 外部 server 不可控」的最坏情形）。
// ===========================================================================

/// 单次工具输出文本的全局字节上限（兜底闸；截断标记带原文字节数，诚实可观测）。
const TOOL_OUTPUT_TEXT_CAP: usize = 256 * 1024;
/// 单次结果最多提取的图片数（防一结果几十图刷爆视觉通路；超出原位置换省略）。
const MAX_EXTRACTED_IMAGES: usize = 4;
/// 参与提取判定的 base64 文本最短长度（更短的当噪声留在文本里）。
const MIN_EXTRACT_B64_LEN: usize = 64;

/// 兜底截断：超限走字节安全截断（多字节字符边界回退，永不 panic）。
fn cap_tool_output_text(s: String) -> String {
    if s.len() <= TOOL_OUTPUT_TEXT_CAP {
        return s;
    }
    let orig = s.len();
    tracing::warn!(
        target: "ice_paw.tool_output",
        bytes = orig,
        cap = TOOL_OUTPUT_TEXT_CAP,
        "工具输出超限，已截断（防上下文炸弹）"
    );
    crate::infra::strings::truncate_to_byte_boundary(
        &s,
        TOOL_OUTPUT_TEXT_CAP,
        Some(&format!(
            "\n...[输出已截断：原文 {orig} 字节，超出单次工具输出上限 {TOOL_OUTPUT_TEXT_CAP} 字节]"
        )),
    )
}

/// 提取文本中内嵌的 base64 图片，原位置换为短占位标记（文本返回去长度、图走视觉通路）。
///
/// 识别两种形态（魔数校验为准，mime 字段只作旁证——伪造 mime 的普通字节不提取）：
/// - JSON 对象 `{ "data": "<base64>", "mimeType"|"mime_type"|"media_type": "image/*" }`
///   （UE5 call_tool 实测形状 `{"returnValue":{"image":{"mimeType":"image/png","data":...}}}`）
/// - 裸 data URI `data:image/png;base64,...`（JSON 内字符串或纯文本均覆盖）
fn extract_embedded_images(text: &mut String) -> Vec<(Vec<u8>, String)> {
    let mut images: Vec<(Vec<u8>, String)> = Vec::new();
    let mut dropped = 0usize;
    if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(text) {
        walk_json_for_images(&mut v, &mut images, &mut dropped);
        if images.is_empty() && dropped == 0 {
            // 纯 JSON 但无内嵌图：保持原文（避免无谓的格式重排）
            return Vec::new();
        }
        *text = serde_json::to_string(&v)
            .unwrap_or_else(|_| "[工具输出图片提取后序列化失败]".to_string());
    } else {
        scan_data_uris(text, &mut images, &mut dropped);
    }
    if dropped > 0 {
        text.push_str(&format!(
            "\n[另有 {dropped} 张内嵌图片超出单次提取上限 {MAX_EXTRACTED_IMAGES}，已省略]"
        ));
    }
    images
}

/// 递归走查 JSON 值：命中「data + image/* mime」对即提取；字符串里的 data URI 同样提取。
fn walk_json_for_images(
    v: &mut serde_json::Value,
    images: &mut Vec<(Vec<u8>, String)>,
    dropped: &mut usize,
) {
    match v {
        serde_json::Value::Object(map) => {
            let mime_is_image = ["mimeType", "mime_type", "media_type"].iter().any(|k| {
                map.get(*k)
                    .and_then(|m| m.as_str())
                    .is_some_and(|m| m.starts_with("image/"))
            });
            if mime_is_image {
                if let Some(data) = map.get("data").and_then(|d| d.as_str()) {
                    if let Some(img) = decode_b64_image(data) {
                        if images.len() < MAX_EXTRACTED_IMAGES {
                            images.push(img);
                            let _ = map.insert(
                                "data".to_string(),
                                serde_json::json!("[图片已提取为图像块，模型可直接查看]"),
                            );
                        } else {
                            *dropped += 1;
                            let _ = map.insert(
                                "data".to_string(),
                                serde_json::json!("[图片超出提取上限已省略]"),
                            );
                        }
                    }
                }
            }
            for (_k, child) in map.iter_mut() {
                walk_json_for_images(child, images, dropped);
            }
        }
        serde_json::Value::Array(items) => {
            for child in items.iter_mut() {
                walk_json_for_images(child, images, dropped);
            }
        }
        serde_json::Value::String(s) if s.starts_with("data:image/") => {
            if let Some(img) = decode_b64_image(s) {
                if images.len() < MAX_EXTRACTED_IMAGES {
                    images.push(img);
                    *s = "[图片已提取为图像块，模型可直接查看]".to_string();
                } else {
                    *dropped += 1;
                    *s = "[图片超出提取上限已省略]".to_string();
                }
            }
        }
        _ => {}
    }
}

/// 纯文本扫描：提取裸 data URI 图片，原位置换为占位标记。
fn scan_data_uris(text: &mut String, images: &mut Vec<(Vec<u8>, String)>, dropped: &mut usize) {
    if !text.contains("data:image/") {
        return;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest: &str = text.as_str();
    while let Some(pos) = rest.find("data:image/") {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + "data:image/".len()..];
        match after.split_once(";base64,") {
            Some((meta, payload)) => {
                let end = payload
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
                    })
                    .unwrap_or(payload.len());
                match decode_b64_image(&payload[..end]) {
                    Some(img) => {
                        if images.len() < MAX_EXTRACTED_IMAGES {
                            images.push(img);
                            out.push_str("[图片已提取为图像块，模型可直接查看]");
                        } else {
                            *dropped += 1;
                            out.push_str("[图片超出提取上限已省略]");
                        }
                    }
                    None => {
                        // 解不开（非图/坏 base64）：原样保留该段继续扫
                        let keep_end = "data:image/".len() + meta.len() + ";base64,".len() + end;
                        out.push_str(&rest[pos..pos + keep_end]);
                    }
                }
                rest = &payload[end..];
            }
            None => {
                // 非 base64 data URI（罕见）：保留前缀继续扫（防死循环）
                out.push_str("data:image/");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    *text = out;
}

/// 解码 base64 图片：data URI 前缀可选；字符集预检 + base64 解码 + 魔数嗅探三重闸，
/// 任一不过返回 None（留在文本里，交给上限截断兜底）。媒体类型以魔数为准。
fn decode_b64_image(data: &str) -> Option<(Vec<u8>, String)> {
    let payload = if let Some(rest) = data.trim().strip_prefix("data:") {
        rest.split_once(";base64,")?.1
    } else {
        data.trim()
    };
    if payload.len() < MIN_EXTRACT_B64_LEN {
        return None;
    }
    if !payload
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
    {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    let media_type = sniff_image_mime(&bytes)?;
    Some((bytes, media_type))
}

/// 图片魔数嗅探（类型判定唯一权威——mime 字段可伪造，魔数不会）。
fn sniff_image_mime(b: &[u8]) -> Option<String> {
    if b.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("image/png".into())
    } else if b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF {
        Some("image/jpeg".into())
    } else if b.starts_with(b"GIF8") {
        Some("image/gif".into())
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp".into())
    } else if b.starts_with(b"BM") {
        Some("image/bmp".into())
    } else {
        None
    }
}

/// 等待前端授权响应。
///
/// 返回值：
/// - `Some(resp)`  用户已决定（`resp.allowed` + `resp.scope` 供按档入账）
/// - `None`        被取消 / 超时
///
/// `cancel` 触发取消时，oneshot receiver 被丢弃，sender 端 send 失败被忽略。
///
/// 失效分支（取消/超时/通道关闭）会 emit `chat:tool-auth-request-cancel`，
/// 让前端按 `request_id` 清除对应授权弹窗，避免残留导致用户对已失效请求操作。
/// 等待授权响应（带取消支持 + 2 分钟超时）——tool_executor 通用授权与
/// delegate 委派授权（2026-09-03）共用，单一实现勿复制。
pub(crate) async fn wait_for_auth_response(
    rx: oneshot::Receiver<ToolAuthResponse>,
    cancel: &crate::harness::chat_state::CancellationToken,
    request_id: &str,
    auth_registry: &ToolAuthRegistry,
    emitter: &dyn crate::harness::r#loop::emitter::LoopEmitter,
    conv_id: &str,
) -> Option<ToolAuthResponse> {
    const TIMEOUT: Duration = Duration::from_secs(120); // 2 分钟——用户不在时快速超时释放会话

    tokio::select! {
        biased;
        // 用户主动取消（对话被停止）
        _ = wait_for_cancel(cancel) => {
            // 清理 sender，避免后续响应泄露
            let _ = auth_registry.take(request_id).await;
            emit_auth_cancel(emitter, request_id, conv_id, "abort");
            None
        }
        // 超时自动拒绝（防止前端崩溃/用户离开导致会话永久锁死）
        _ = tokio::time::sleep(TIMEOUT) => {
            tracing::warn!(
                target: "ice_paw.tool_auth",
                "授权请求超时（{} 秒）: request_id={}",
                TIMEOUT.as_secs(),
                request_id,
            );
            let _ = auth_registry.take(request_id).await;
            emit_auth_cancel(emitter, request_id, conv_id, "timeout");
            None
        }
        // 收到前端响应
        msg = rx => {
            match msg {
                Ok(resp) => Some(resp),
                Err(_) => {
                    // sender 被 drop → 视为取消
                    emit_auth_cancel(emitter, request_id, conv_id, "cancelled");
                    None
                }
            }
        }
    }
}

/// 通知前端清除对应授权弹窗（授权请求失效时调用）。
/// 与 `proposal_tool::emit_proposal_cancel` 对称。emit 失败仅 warn。
fn emit_auth_cancel(
    emitter: &dyn crate::harness::r#loop::emitter::LoopEmitter,
    request_id: &str,
    conv_id: &str,
    reason: &str,
) {
    crate::harness::r#loop::emitter::emit_ser(
        emitter,
        "chat:tool-auth-request-cancel",
        &PendingRequestCancelPayload {
            request_id: request_id.into(),
            conversation_id: conv_id.into(),
            reason: reason.into(),
        },
    );
}

/// 等待 CancellationToken 触发（包装成 future）
pub(crate) async fn wait_for_cancel(token: &crate::harness::chat_state::CancellationToken) {
    // 简单的轮询（100ms 粒度）。CancellationToken 当前未提供异步 wait，
    // 这里用低开销循环等价实现。后续如果改成 watch channel 可以直接 select。
    loop {
        if token.is_cancelled() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// UTC 墙钟，格式与 SQLite `datetime('now')` 一致（`YYYY-MM-DD HH:MM:SS`）。
/// 供 tool_calls 审计记录起止时间，便于 SQL 直接做时间差/排序。
fn now_sql() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

struct ToolAuthInspection {
    decision: AuthorizationDecision,
    paths: Vec<ToolAuthPath>,
    directory_path: Option<String>,
}

/// 每条路径可以由不同来源覆盖，但不能用其中一条的授权代替整个调用的授权。
/// 未覆盖时只发一张整次调用的审批卡，目录档仅记住首个未授权路径对应的目录。
async fn inspect_tool_for_auth(
    registry: &McpRegistry,
    tool_name: &str,
    args: &str,
    workspace: &Option<PathBuf>,
    whitelist: &PathWhitelistConfig,
    session: &PathAuthSession,
) -> ToolAuthInspection {
    let level = registry
        .get(tool_name)
        .await
        .map_or(AuthorizationLevel::Always, |tool| {
            tool.authorization_level()
        });
    let extracted = extract_paths_from_args(args);
    let mut paths = Vec::new();
    let mut representative_key = String::new();

    let decision = if matches!(level, AuthorizationLevel::PathWhitelist) && !extracted.is_empty() {
        let mut decision = AuthorizationDecision::Allow;
        for (key, path) in extracted {
            let resolved = crate::infra::auth_path::resolve(Path::new(&path));
            let resolved_path = resolved.as_ref().ok().and_then(|target| {
                let actual = crate::infra::path_norm::strip_verbatim(target)
                    .to_string_lossy()
                    .into_owned();
                (crate::infra::path_norm::auth_cache_key(&path)
                    != crate::infra::path_norm::auth_cache_key(&actual))
                .then_some(actual)
            });
            let mut path_decision = if path_within_workspace(&path, workspace) {
                AuthorizationDecision::Allow
            } else {
                check_authorization_with_session(level, &path, whitelist, tool_name, args, session)
                    .await
            };
            if let AuthorizationDecision::Confirm {
                file_path, reason, ..
            } = &mut path_decision
            {
                match &resolved {
                    Ok(_) => {
                        // 用户批准的是所见的真实落点，后续授权记忆不能跟随原链接改指向。
                        if let Some(actual) = &resolved_path {
                            *file_path = actual.clone();
                            *reason = format!("路径指向未授权位置 '{}'，请确认本次访问", actual);
                        }
                    }
                    Err(error) => {
                        *reason = "无法确认路径的实际位置，链接可能失效或目录不可访问；请检查路径后重试，或仅批准本次访问".into();
                        tracing::warn!(target: "ice_paw.tool_auth", path = %path, error = %error,
                            "真实路径解析失败，不使用路径授权放行");
                    }
                }
            }
            let requires_approval = !matches!(path_decision, AuthorizationDecision::Allow);
            if requires_approval && matches!(decision, AuthorizationDecision::Allow) {
                representative_key = key.clone();
                decision = path_decision;
            }
            paths.push(ToolAuthPath {
                key,
                path,
                resolved_path,
                requires_approval,
            });
        }
        if matches!(decision, AuthorizationDecision::Allow) && paths.len() > 1 {
            tracing::info!(
                target: "ice_paw.tool_auth",
                tool = %tool_name,
                path_count = paths.len(),
                "全部参与路径已获授权"
            );
        }
        decision
    } else {
        // 空路径不能借 all() 的空集结果免问；Confirm 级工具不使用路径授权。
        let (key, path) = extracted.first().cloned().unwrap_or_default();
        representative_key = key;
        check_authorization_with_session(level, &path, whitelist, tool_name, args, session).await
    };
    let directory_path = match &decision {
        AuthorizationDecision::Confirm { file_path, .. } => {
            if matches!(level, AuthorizationLevel::PathWhitelist) {
                crate::infra::auth_path::resolve(Path::new(file_path))
                    .ok()
                    .and_then(|target| {
                        let display = crate::infra::path_norm::strip_verbatim(&target);
                        dir_grant_target(&representative_key, &display.to_string_lossy())
                    })
            } else {
                dir_grant_target(&representative_key, file_path)
            }
        }
        _ => None,
    };
    ToolAuthInspection {
        decision,
        paths,
        directory_path,
    }
}

/// 解析 agent 的 workspace 根路径（canonicalize，用于 workspace 内免授权判断）。
/// agent 无 workspace 或路径不存在 → None（回退到正常授权流程）。
pub(crate) async fn resolve_agent_workspace(pool: &SqlitePool, agent_id: &str) -> Option<PathBuf> {
    let agent = repo::agent::get_by_id(pool, agent_id).await.ok()?;
    let ws = agent.workspace_path?;
    Path::new(&ws).canonicalize().ok()
}

/// 构造工具执行上下文（解析 workspace：project 优先，回退 agent workspace）。
///
/// 供钩子接入点（BeforeLlm / ConversationStart / ConversationEnd）与 loop_engine
/// 主流程复用，统一 workspace 解析逻辑。execute_tool_round 主流程的 tool_ctx
/// 原先在 loop_engine 内联构造，现已改为调用本函数。
pub(crate) async fn build_tool_ctx(
    pool: &SqlitePool,
    conv_id: String,
    agent_id: String,
    project_id: Option<String>,
    api_key: Option<String>,
) -> ToolContext {
    // workspace 解析：project 绑定了 workspace_path → 用项目源码根；
    // 否则回退 agent workspace。
    let project_ws: Option<String> = match &project_id {
        Some(pid) => repo::project::get_by_id(pool, pid)
            .await
            .ok()
            .and_then(|p| p.workspace_path)
            .and_then(|ws| Path::new(&ws).canonicalize().ok())
            .map(|p| p.to_string_lossy().to_string()),
        None => None,
    };
    let agent_ws = resolve_agent_workspace(pool, &agent_id)
        .await
        .map(|p| p.to_string_lossy().to_string());
    ToolContext {
        tool_use_id: None,
        conv_id,
        agent_id,
        project_id,
        workspace: project_ws.or(agent_ws),
        pool: pool.clone(),
        api_key,
        app_handle: None,
        proposal_registry: None,
        // turn 归组键由 execute_tool_round 富化注入（工具轮内有 ev 上下文）；
        // 构造点（hooks 等 turn 语境之外）恒 None
        turn_id: None,
        cancel: None,
    }
}

/// 判断 file_path 是否在 agent workspace 内。
///
/// 新文件也解析已有父目录的真实落点，再做组件级比较；不能因为末端不存在
/// 就忽略父目录的链接。解析失败不视为工作区内，交由普通审批流程处理。
fn path_within_workspace(file_path: &str, workspace: &Option<PathBuf>) -> bool {
    let Some(ws) = workspace else {
        return false;
    };
    let Ok(target) = crate::infra::auth_path::resolve(Path::new(file_path)) else {
        return false;
    };
    let Ok(root) = crate::infra::auth_path::resolve(ws) else {
        return false;
    };
    crate::infra::path_norm::path_within(&target, &root)
}

/// 从工具参数 JSON 提取**全部**路径字段（`path` / `file_path` / `dir` / `source` /
/// `destination`），按该优先级排序返回 `(字段名, 路径)` 列表。
/// 授权判定后才选出首个未授权路径作为审批代表，保留字段名以正确计算目录授权范围。
///
/// 双路径工具（`move_file`/`copy_file` 的 source+destination）全部入列：每条路径
/// 都须经工作区、白名单、会话授权判定，destination 不得成为旁路面。
/// 工具内的 `reject_sensitive` 是敏感路径防御（/proc 等 + agent.yaml），不含
/// workspace 边界，两层职责互补不互代。多路径数组（`read_multiple_files` 的 paths）
/// 无法逐字段提取，不入列——回退到弹窗确认。
fn extract_paths_from_args(args: &str) -> Vec<(String, String)> {
    let Ok(parsed) = serde_json::from_str::<Value>(args) else {
        return Vec::new();
    };
    ["path", "file_path", "dir", "source", "destination"]
        .iter()
        .filter_map(|key| {
            parsed
                .get(key)
                .and_then(|v| v.as_str())
                .map(|s| (key.to_string(), s.to_string()))
        })
        .collect()
}

/// 「允许此目录」档的入账目标（#11）。
///
/// - 参数字段是 `dir` → 路径本身就是目录，原样入账（list_directory 等）
/// - 其它字段（path/file_path/source/destination）→ 入账父目录
///   （对 `C:\ws\a.txt` 批「此目录」意图是「a.txt 所在的 ws」，而非精确到文件）
/// - 无路径（Confirm 级工具）→ `None`，调用方退化为工具档
fn dir_grant_target(path_key: &str, file_path: &str) -> Option<String> {
    if file_path.is_empty() {
        return None;
    }
    if path_key == "dir" {
        return Some(file_path.to_string());
    }
    Path::new(file_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .or_else(|| Some(file_path.to_string()))
}

// ==========================================================================
// 单元测试
// ==========================================================================

#[cfg(test)]
mod auth_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造可过魔数嗅探的测试 PNG（≥ MIN_EXTRACT_B64_LEN 对应解码字节数）。
    fn test_png_bytes() -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend(std::iter::repeat_n(0x11u8, 72));
        v
    }

    #[test]
    fn extract_embedded_images_json_field_ue5_shape() {
        let png = test_png_bytes();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let mut text =
            format!(r#"{{"returnValue":{{"image":{{"mimeType":"image/png","data":"{b64}"}}}}}}"#);
        let images = extract_embedded_images(&mut text);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].0, png);
        assert_eq!(images[0].1, "image/png");
        assert!(!text.contains(&b64), "base64 应已从文本中移除");
        assert!(text.contains("图片已提取为图像块"));
        // 提取替换后仍是合法 JSON
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
    }

    #[test]
    fn extract_embedded_images_plain_json_without_image_untouched() {
        let orig = r#"{"ok":true,"items":[{"name":"Cube_3"}]}"#;
        let mut text = orig.to_string();
        let images = extract_embedded_images(&mut text);
        assert!(images.is_empty());
        assert_eq!(text, orig, "无内嵌图的 JSON 保持原文（零格式重排）");
    }

    #[test]
    fn extract_embedded_images_data_uri_plain_text() {
        let png = test_png_bytes();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let mut text = format!("前文说明 data:image/png;base64,{b64} 后文说明");
        let images = extract_embedded_images(&mut text);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].1, "image/png");
        assert!(text.contains("前文说明") && text.contains("后文说明"));
        assert!(!text.contains(&b64));
        assert!(text.contains("图片已提取为图像块"));
    }

    #[test]
    fn extract_embedded_images_skips_non_image_magic() {
        // mime 声称 image/png 但字节非图（魔数不匹配）→ 不提取、原文不动
        let fake = vec![0u8; 128];
        let b64 = base64::engine::general_purpose::STANDARD.encode(&fake);
        let orig = format!(r#"{{"mimeType":"image/png","data":"{b64}"}}"#);
        let mut text = orig.clone();
        let images = extract_embedded_images(&mut text);
        assert!(images.is_empty());
        assert_eq!(text, orig);
    }

    #[test]
    fn extract_embedded_images_caps_at_limit() {
        let png = test_png_bytes();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let arr: Vec<String> = (0..6)
            .map(|_| format!(r#"{{"mimeType":"image/png","data":"{b64}"}}"#))
            .collect();
        let mut text = format!("[{}]", arr.join(","));
        let images = extract_embedded_images(&mut text);
        assert_eq!(images.len(), MAX_EXTRACTED_IMAGES);
        assert!(text.contains("另有 2 张"), "超出上限的图要诚实披露：{text}");
    }

    #[test]
    fn extract_embedded_images_short_base64_left_alone() {
        // 短于噪声阈值的 base64（小图标）留在文本里
        let b64 = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3, 4]);
        let orig = format!(r#"{{"mimeType":"image/png","data":"{b64}"}}"#);
        let mut text = orig.clone();
        assert!(extract_embedded_images(&mut text).is_empty());
        assert_eq!(text, orig);
    }

    #[test]
    fn cap_tool_output_text_small_untouched() {
        let s = "a".repeat(1000);
        assert_eq!(cap_tool_output_text(s.clone()), s);
    }

    #[test]
    fn cap_tool_output_text_truncates_with_honest_marker() {
        let s = "a".repeat(TOOL_OUTPUT_TEXT_CAP + 50_000);
        let out = cap_tool_output_text(s.clone());
        assert!(out.len() <= TOOL_OUTPUT_TEXT_CAP);
        assert!(out.contains("输出已截断"));
        assert!(
            out.contains(&format!("原文 {}", TOOL_OUTPUT_TEXT_CAP + 50_000)),
            "截断标记要带原文字节数：{out}"
        );
    }

    #[test]
    fn cap_tool_output_text_cjk_boundary_safe() {
        // 多字节字符边界不 panic（truncate_to_byte_boundary 保证）
        let s = "中".repeat(TOOL_OUTPUT_TEXT_CAP / 3 + 10_000);
        let out = cap_tool_output_text(s);
        assert!(out.len() <= TOOL_OUTPUT_TEXT_CAP);
        assert!(out.contains("输出已截断"));
    }

    #[test]
    fn extract_paths_from_args_with_path() {
        assert_eq!(
            extract_paths_from_args(r#"{"path":"/etc/passwd"}"#),
            vec![("path".into(), "/etc/passwd".into())]
        );
    }

    #[test]
    fn extract_paths_from_args_with_file_path() {
        assert_eq!(
            extract_paths_from_args(r#"{"file_path":"/home/x.txt"}"#),
            vec![("file_path".into(), "/home/x.txt".into())]
        );
    }

    #[test]
    fn extract_paths_from_args_with_dir() {
        assert_eq!(
            extract_paths_from_args(r#"{"dir":"/var"}"#),
            vec![("dir".into(), "/var".into())]
        );
    }

    #[test]
    fn extract_paths_from_args_dual_path_both_extracted() {
        // Q1：move_file/copy_file 的 source+destination 全部入列（all-match 判定用），
        // source 仍居首作为代表路径（展示与「此目录」入账）
        assert_eq!(
            extract_paths_from_args(r#"{"source":"/a/b.txt","destination":"/c/b.txt"}"#),
            vec![
                ("source".into(), "/a/b.txt".into()),
                ("destination".into(), "/c/b.txt".into()),
            ]
        );
    }

    #[test]
    fn extract_paths_from_args_missing() {
        assert_eq!(
            extract_paths_from_args(r#"{"other":"x"}"#),
            Vec::<(String, String)>::new()
        );
    }

    #[test]
    fn extract_paths_from_args_invalid_json() {
        assert_eq!(
            extract_paths_from_args("not json"),
            Vec::<(String, String)>::new()
        );
    }

    // ===== #11「允许此目录」档入账目标推导 =====

    #[test]
    fn dir_grant_target_dir_arg_is_itself() {
        // dir 参数：路径就是目录，原样入账（不升到父级——那会连带兄弟目录）
        assert_eq!(
            dir_grant_target("dir", "/ws/project"),
            Some("/ws/project".into())
        );
    }

    #[test]
    fn dir_grant_target_file_arg_takes_parent() {
        assert_eq!(
            dir_grant_target("path", "/ws/project/a.txt"),
            Some("/ws/project".into())
        );
        assert_eq!(
            dir_grant_target("file_path", "/ws/project/sub/b.txt"),
            Some("/ws/project/sub".into())
        );
    }

    #[test]
    fn dir_grant_target_empty_path_falls_to_tool_grant() {
        // 无路径（Confirm 级工具）→ None → 调用方退化为工具档
        assert_eq!(dir_grant_target("", ""), None);
        assert_eq!(dir_grant_target("path", ""), None);
    }

    #[test]
    fn dir_grant_target_root_level_file_falls_to_itself() {
        // 无父可取的极端形态（词法 parent 为空）→ 文件本身入账，
        // 由 auth_cache_key 归一兜底
        assert_eq!(
            dir_grant_target("path", "bare.txt"),
            Some("bare.txt".into())
        );
    }

    #[tokio::test]
    async fn registry_register_and_respond() {
        let reg = ToolAuthRegistry::new();
        let req_id = "req-1".to_string();
        let rx = reg.register(req_id.clone()).await;
        assert_eq!(reg.pending_count().await, 1);

        // 异步响应
        let reg2 = reg.clone();
        tokio::spawn(async move {
            reg2.respond(ToolAuthResponse {
                request_id: req_id.clone(),
                allowed: true,
                scope: AuthScope::ThisDir,
                delegation_grant: None,
            })
            .await;
        });

        let resp = rx.await.unwrap();
        assert!(resp.allowed);
        assert_eq!(resp.scope, AuthScope::ThisDir);
        // 响应后 sender 已被取出
        assert_eq!(reg.pending_count().await, 0);
    }

    #[tokio::test]
    async fn registry_respond_unknown_id_returns_false() {
        let reg = ToolAuthRegistry::new();
        let handled = reg
            .respond(ToolAuthResponse {
                request_id: "nope".into(),
                allowed: false,
                scope: AuthScope::Once,
                delegation_grant: None,
            })
            .await;
        assert!(!handled);
    }

    #[tokio::test]
    async fn registry_take_removes_sender() {
        let reg = ToolAuthRegistry::new();
        let req_id = "req-take".to_string();
        let _rx = reg.register(req_id.clone()).await;
        assert_eq!(reg.pending_count().await, 1);
        let taken = reg.take(&req_id).await;
        assert!(taken.is_some());
        assert_eq!(reg.pending_count().await, 0);
    }

    #[tokio::test]
    async fn registry_clone_shares_state() {
        let reg1 = ToolAuthRegistry::new();
        let reg2 = reg1.clone();
        let _rx = reg1.register("shared".into()).await;
        assert_eq!(reg2.pending_count().await, 1);
    }

    // ===== workspace 内免授权：path_within_workspace =====

    #[test]
    fn path_within_workspace_matches_inside() {
        let ws = Some(std::env::temp_dir());
        let inside = std::env::temp_dir().join("some_file.txt");
        assert!(path_within_workspace(inside.to_str().unwrap(), &ws));
    }

    #[test]
    fn path_within_workspace_rejects_outside() {
        let ws = Some(std::env::temp_dir());
        assert!(!path_within_workspace(
            "C:/Windows/System32/drivers/etc/hosts",
            &ws
        ));
    }

    #[test]
    fn path_within_workspace_none_workspace() {
        assert!(!path_within_workspace("/any/path", &None));
    }

    #[test]
    fn path_within_workspace_nonexistent_inside() {
        // 0.3.5 生产 bug 回归：workspace 走 canonicalize（Windows 得 \\?\ 形），
        // 目标是 workspace 内尚不存在的路径（新建文件/未建目录）——
        // 旧实现恒 false → 误弹审批
        let ws_path = std::env::temp_dir()
            .canonicalize()
            .expect("temp dir 应存在");
        let ws = Some(ws_path.clone());
        let inside_new = ws_path.join("no_such_dir_p1r12").join("new_file.txt");
        assert!(path_within_workspace(inside_new.to_str().unwrap(), &ws));
    }

    #[test]
    fn path_within_workspace_dotdot_traversal_rejected() {
        // 安全回归：字符串前缀曾被 `..` 穿越骗过（/tmp/../../x starts_with /tmp）
        let ws_path = std::env::temp_dir()
            .canonicalize()
            .expect("temp dir 应存在");
        let ws = Some(ws_path.clone());
        let escape = ws_path.join("..").join("..").join("no_such_top_p1r12");
        assert!(!path_within_workspace(escape.to_str().unwrap(), &ws));
    }
}
