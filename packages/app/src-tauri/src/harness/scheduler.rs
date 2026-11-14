//! 定时任务调度与执行（0.9.3，设计真相源 docs/scheduled-tasks-design.md）。
//!
//! 架构 = MA-3 消费模型复用（`inbox.rs::consume_pending` 同款）：到点 → 载体会话
//! 懒建/复用 → 物化带标注的 user 消息 → [`session_runner::run_agent_turn`] 全链路
//! （预算/工具/hooks/事件照常，零新执行路径）→ 写执行记录 + 算下次运行 + 可选
//! 结果转发（MA-3 `deliver`，目标会话按其收件政策消费）。
//!
//! ## 触发源
//!
//! 1. [`spawn_scheduler`]——60s tick 扫 due（`enabled ∧ next_run <= now`）逐个串行
//!    执行（单循环天然满足全局并发 1；会话撞忙则本轮跳过下轮重试）；
//! 2. [`spawn_boot_sweep`]——boot 延迟 30s 扫错过的任务，按任务级 `miss_policy`
//!    分叉：`run_once` 补跑一次最新（多次错过不连跑，steer boot_sweep 同款防风暴）
//!    / `skip` 记 `missed` 留痕并顺延；
//! 3. `run_scheduled_task_now` 命令——手动触发（独立于计划：不动 next_run）。
//!
//! ## 载体与转发（设计 §3 拍板：仅专属会话 + 投递伪绑定）
//!
//! 载体会话懒建（首跑物化时创建并回写 `target_conv_id`，创建后不可改绑）；
//! 「结果出现在某个既有会话」由转发投递实现。**项目边界适配**：懒建时若配置了
//! 转发目标，载体会话挂目标同项目（MA-3 硬边界要求源与目标同项目——散落源双向
//! 不可投）；后改转发目标到异项目会投递失败（run 记录披露），换任务或改回。
//!
//! ## 护栏
//!
//! - 任务级最小触发间隔 [`MIN_INTERVAL_MINUTES`]（10 分钟，interval 档创建/更新时
//!   钳制——防误配分钟级连跑风暴）；
//! - 定时扫描循环内串行；同一任务跨手动、定时和补跑入口互斥，旧到期项不重放；
//! - 预检失败（agent 配置/provider 创建等）在调度触发下也记 error run 并推进
//!   next_run——坏任务不每分钟重试；手动触发则 Err 回显给用户。

use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, NaiveTime, TimeZone};
use sqlx::SqlitePool;
use tauri::{AppHandle, Manager};
use uuid::Uuid;

use crate::commands::agent_cmd::AgentCmd;
use crate::db::models::ScheduledTaskRow;
use crate::db::repo::task;
use crate::error::{AppError, AppResult};
use crate::harness::chat_state::ChatState;
use crate::harness::provider;
use crate::harness::session_runner::{self, AgentTurnInput, TurnEnv, TurnSummary};
use crate::infra::protocol::ContentBlock;

mod authorization;
pub mod editing;
mod execution_guard;

use execution_guard::{Admission, ClaimedTask, Trigger};

/// 调度 tick 周期。
pub const TICK: Duration = Duration::from_secs(60);
/// 任务级最小触发间隔（分钟）——interval 档钳制下限（护栏，防误配风暴）。
pub const MIN_INTERVAL_MINUTES: i64 = 10;
/// 执行记录摘要上限（字符）——完整回复在载体会话里，这里只要可扫读的截断。
pub const RUN_SUMMARY_MAX: usize = 200;
/// boot 扫尾初始延迟：避开 boot 迁移/自愈/图片外置写峰（space.rs 同款）。
const BOOT_SWEEP_DELAY: Duration = Duration::from_secs(30);

// =========================================================================
// 调度解析（纯函数，单测友好）
// =========================================================================

/// 调度档位（schedule_data JSON 的解析形态）。
#[derive(Debug, Clone, PartialEq)]
pub enum SchedSpec {
    /// 一次性（本地时间 'YYYY-MM-DD HH:MM:SS'）
    Once(DateTime<Local>),
    /// 每天 HH:MM
    Daily { time: NaiveTime },
    /// 每周几 HH:MM——weekdays 用 chrono 风格 0=周一 … 6=周日（前端词表对齐）
    Weekly { weekdays: Vec<u64>, time: NaiveTime },
    /// 每隔 N 分钟（受 MIN_INTERVAL_MINUTES 钳制）
    Interval { minutes: i64 },
    /// cron 表达式（6/7 域，标准分 时 日 月 周 [秒]）
    Cron(String),
}

#[derive(serde::Deserialize)]
struct OnceData {
    at: String,
}
#[derive(serde::Deserialize)]
struct TimeOnlyData {
    time: String,
}
#[derive(serde::Deserialize)]
struct WeeklyData {
    weekdays: Vec<u64>,
    time: String,
}
#[derive(serde::Deserialize)]
struct IntervalData {
    minutes: i64,
}
#[derive(serde::Deserialize)]
struct CronData {
    expr: String,
}

fn parse_hhmm(s: &str) -> AppResult<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M")
        .map_err(|e| AppError::Internal(format!("时间格式无效（应为 HH:MM）: {s} — {e}")))
}

fn parse_local(s: &str) -> AppResult<DateTime<Local>> {
    let naive = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").map_err(|e| {
        AppError::Internal(format!(
            "时间格式无效（应为 YYYY-MM-DD HH:MM:SS）: {s} — {e}"
        ))
    })?;
    Local
        .from_local_datetime(&naive)
        .single()
        .ok_or_else(|| AppError::Internal(format!("本地时间不存在或歧义（DST 边界）: {s}")))
}

/// 解析 schedule_kind + schedule_data → SchedSpec。interval 档钳制最小间隔。
pub fn parse_spec(kind: &str, data: &str) -> AppResult<SchedSpec> {
    match kind {
        "once" => {
            let d: OnceData = serde_json::from_str(data)
                .map_err(|e| AppError::Internal(format!("once 档位载荷无效: {e}")))?;
            Ok(SchedSpec::Once(parse_local(&d.at)?))
        }
        "daily" => {
            let d: TimeOnlyData = serde_json::from_str(data)
                .map_err(|e| AppError::Internal(format!("daily 档位载荷无效: {e}")))?;
            Ok(SchedSpec::Daily {
                time: parse_hhmm(&d.time)?,
            })
        }
        "weekly" => {
            let d: WeeklyData = serde_json::from_str(data)
                .map_err(|e| AppError::Internal(format!("weekly 档位载荷无效: {e}")))?;
            if d.weekdays.is_empty() || d.weekdays.iter().any(|&w| w > 6) {
                return Err(AppError::Internal(
                    "weekly 档位 weekdays 无效（应为 0-6 非空数组，0=周一）".into(),
                ));
            }
            Ok(SchedSpec::Weekly {
                weekdays: d.weekdays,
                time: parse_hhmm(&d.time)?,
            })
        }
        "interval" => {
            let d: IntervalData = serde_json::from_str(data)
                .map_err(|e| AppError::Internal(format!("interval 档位载荷无效: {e}")))?;
            Ok(SchedSpec::Interval {
                minutes: d.minutes.max(MIN_INTERVAL_MINUTES),
            })
        }
        "cron" => {
            let d: CronData = serde_json::from_str(data)
                .map_err(|e| AppError::Internal(format!("cron 档位载荷无效: {e}")))?;
            // 解析即校验（坏表达式在创建/更新时暴露，不拖到调度期）
            cron::Schedule::from_str(&d.expr)
                .map_err(|e| AppError::Internal(format!("cron 表达式无效: {e}")))?;
            Ok(SchedSpec::Cron(d.expr))
        }
        other => Err(AppError::Internal(format!("未知调度档位: {other}"))),
    }
}

/// after 之后（严格大于）的下一次运行时刻；None = 一次性任务已过时。
pub fn next_run_after(spec: &SchedSpec, after: DateTime<Local>) -> Option<DateTime<Local>> {
    match spec {
        SchedSpec::Once(at) => (*at > after).then_some(*at),
        SchedSpec::Daily { time } => {
            let mut day = after.date_naive();
            loop {
                let cand = day.and_time(*time);
                if let Some(dt) = Local.from_local_datetime(&cand).single() {
                    if dt > after {
                        return Some(dt);
                    }
                }
                // DST 歧义/不存在（凌晨 2:30 类）→ 跳过该天取次日，不硬造时刻
                day += chrono::Duration::days(1);
            }
        }
        SchedSpec::Weekly { weekdays, time } => {
            let mut day = after.date_naive();
            loop {
                let wd = day.weekday().num_days_from_monday() as u64;
                if weekdays.contains(&wd) {
                    if let Some(dt) = Local.from_local_datetime(&day.and_time(*time)).single() {
                        if dt > after {
                            return Some(dt);
                        }
                    }
                }
                day += chrono::Duration::days(1);
            }
        }
        SchedSpec::Interval { minutes } => Some(after + chrono::Duration::minutes(*minutes)),
        SchedSpec::Cron(expr) => {
            let sched = cron::Schedule::from_str(expr).ok()?;
            // after 用调用方时区（本地）——cron 字段按本地时间解释（「0 9 * * *」
            // = 本地每天 9 点，用户心智；非 UTC）
            sched.after(&after).next()
        }
    }
}

/// 预览未来 n 个运行时点（cron 逃生舱防写错——前端表单实时显示）。
pub fn preview_next_runs(spec: &SchedSpec, n: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(n);
    let mut cursor = Local::now();
    for _ in 0..n {
        match next_run_after(spec, cursor) {
            Some(next) => {
                out.push(next.format("%Y-%m-%d %H:%M:%S").to_string());
                cursor = next;
            }
            None => break,
        }
    }
    out
}

// 存库格式：本地调度时刻 → UTC 字符串（单一真相源在 repo::task::fmt_store）。
use crate::db::repo::task::fmt_store;

// =========================================================================
// 执行器
// =========================================================================

/// 执行结果（手动/调度触发共用）。
#[derive(Debug)]
pub enum ExecOutcome {
    /// 回合已发起并完成（run 行已落终态）
    Ran,
    /// 任务或载体会话正忙（调度触发下轮重试；手动触发同步提示）。
    Busy,
    /// 自动触发快照已失效，或 boot 按当前 skip 政策完成顺延。
    Skipped,
}

/// 执行记录与自动转发共用同一个终态判定，收到完成信号不等于任务成功。
struct TaskCompletion {
    status: &'static str,
    finish_reason: String,
    text: String,
    error: Option<String>,
}

impl TaskCompletion {
    fn from_summary(summary: TurnSummary, cancelled: bool) -> Self {
        let reason = summary.finish_reason;
        let text = summary.final_text.trim().to_string();
        let (status, error) = if let Some(error) = summary.error {
            (
                "error",
                Some(format!(
                    "任务未完成：{}。请查看执行会话中的错误详情，处理后重试。",
                    crate::infra::strings::mask_credentials(&error)
                )),
            )
        } else if crate::harness::mcp::delegate::is_normal_completion(&reason) {
            ("done", None)
        } else if matches!(reason.as_str(), "abort" | "cancelled") && cancelled {
            (
                "stopped",
                Some("任务已停止：本轮收到了停止请求。已有输出已保留，可打开执行会话查看。".into()),
            )
        } else {
            let cause = match reason.as_str() {
                "budget_exceeded" => "已达到预算上限，结果可能不完整",
                "length" | "max_tokens" => "模型输出达到长度上限，结果可能不完整",
                "stuck" | "doom_loop" => "检测到重复执行，已触发保护性停止",
                "tool_use" | "tool_calls" => "工具调用流程尚未正常结束",
                "abort" | "aborted" | "interrupted" | "cancelled" => "执行异常中断，未确认正常完成",
                _ => "执行未正常结束",
            };
            (
                "error",
                Some(format!(
                    "任务未完成：{cause}（终止原因：{}）。请查看已有输出和执行轨迹，处理后重试。",
                    crate::infra::strings::mask_credentials(&reason)
                )),
            )
        };
        Self {
            status,
            finish_reason: crate::infra::strings::mask_credentials(&reason),
            text,
            error,
        }
    }

    fn start_failed(error: &AppError, cancelled: bool) -> Self {
        if matches!(error, AppError::Cancelled) && cancelled {
            Self {
                status: "stopped",
                finish_reason: "cancelled".into(),
                text: String::new(),
                error: Some(
                    "任务已停止：准备执行期间收到了停止请求。需要继续时可重新运行。".into(),
                ),
            }
        } else {
            Self {
                status: "error",
                finish_reason: "start_failed".into(),
                text: String::new(),
                error: Some(crate::infra::strings::mask_credentials(&error.to_string())),
            }
        }
    }

    fn signal_lost() -> Self {
        Self {
            status: "error",
            finish_reason: "completion_signal_lost".into(),
            text: String::new(),
            error: Some(
                "任务未完成：未收到执行结果，无法确认完成状态。请查看执行会话后重试。".into(),
            ),
        }
    }

    fn forward_text(&self) -> Option<&str> {
        (self.status == "done" && !self.text.is_empty()).then_some(self.text.as_str())
    }
}

/// 先持久化真实终态再允许转发；日志只写结果与错误，不输出任务正文。
async fn record_completion(
    pool: &SqlitePool,
    task_id: &str,
    run_id: &str,
    conv_id: &str,
    completion: &TaskCompletion,
) -> AppResult<()> {
    let short: String = completion.text.chars().take(RUN_SUMMARY_MAX).collect();
    if let Err(error) = task::finish_run(
        pool,
        run_id,
        completion.status,
        (!short.is_empty()).then_some(short.as_str()),
        completion.error.as_deref(),
    )
    .await
    {
        tracing::error!(target: "ice_paw.scheduler", task_id, run_id, conv_id,
            status = completion.status, finish_reason = %completion.finish_reason,
            error = %crate::infra::strings::mask_credentials(&error.to_string()),
            "定时任务结果未能保存，取消自动转发");
        return Err(error);
    }
    if completion.status == "error" {
        tracing::warn!(target: "ice_paw.scheduler", task_id, run_id, conv_id,
            status = completion.status, finish_reason = %completion.finish_reason,
            reason = completion.error.as_deref().unwrap_or(""), "定时任务未完成");
    } else {
        tracing::info!(target: "ice_paw.scheduler", task_id, run_id, conv_id,
            status = completion.status, finish_reason = %completion.finish_reason,
            "定时任务回合结束");
    }
    Ok(())
}

/// 自动入口：先按任务 ID 占用，再验证扫描时的到期项仍有效。
async fn execute_task(
    app: &AppHandle,
    pool: &SqlitePool,
    snapshot: &ScheduledTaskRow,
    trigger: Trigger,
) -> AppResult<ExecOutcome> {
    match execution_guard::admit(pool, execution_guard::global(), &snapshot.id, trigger).await? {
        Admission::Busy => {
            tracing::info!(target: "ice_paw.scheduler", task_id = %snapshot.id,
                "任务正在准备或执行，本次自动触发跳过，计划保持不变");
            Ok(ExecOutcome::Busy)
        }
        Admission::Skipped => {
            tracing::info!(target: "ice_paw.scheduler", task_id = %snapshot.id,
                "任务已删除、停用或到期计划已变，本次旧触发不再执行");
            Ok(ExecOutcome::Skipped)
        }
        Admission::Ready(claimed) => execute_claimed(app, pool, claimed, &mut None).await,
    }
}

/// 同一任务的占用持续到结果记录、计划推进和转发全部结束。
/// 手动入口在运行记录落库后应答，不必等待整个模型回合。
async fn execute_claimed(
    app: &AppHandle,
    pool: &SqlitePool,
    claimed: Box<ClaimedTask>,
    accepted: &mut Option<tokio::sync::oneshot::Sender<AppResult<()>>>,
) -> AppResult<ExecOutcome> {
    let t = &claimed.task;
    let scheduled = claimed.trigger.scheduled();
    let spec = match parse_spec(&t.schedule_kind, &t.schedule_data) {
        Ok(s) => s,
        Err(e) => {
            // 档位坏（手改库等）——调度触发记 error run + 推进 next 防每分钟重试
            if scheduled {
                record_error_run(pool, t, None, &e.to_string()).await;
                advance_schedule(
                    pool,
                    t,
                    &spec_placeholder(&t.schedule_kind, &t.schedule_data),
                )
                .await;
            }
            return Err(e);
        }
    };

    // boot skip 也持有同一任务占用，并消费锁内重读的 miss_policy。
    if matches!(claimed.trigger, Trigger::Boot { .. }) && t.miss_policy == "skip" {
        let next = next_run_after(&spec, Local::now()).map(fmt_store);
        if task::schedule_next_if_current(pool, t, next.as_deref(), next.is_none().then_some(0))
            .await?
        {
            if let Some(conv_id) = &t.target_conv_id {
                let run_id = Uuid::new_v4().to_string();
                task::insert_run(pool, &run_id, &t.id, conv_id).await?;
                task::finish_run(pool, &run_id, "missed", None, None).await?;
            }
            tracing::info!(target: "ice_paw.scheduler", task_id = %t.id,
                "错过任务按最新 skip 政策顺延");
        }
        return Ok(ExecOutcome::Skipped);
    }

    // --- 预检：agent 凭据 + provider（同 inbox 消费模型；失败不静默） ---
    let pre = async {
        let agent_cmd = app.state::<std::sync::Arc<dyn AgentCmd>>().inner().clone();
        let creds = agent_cmd
            .get_with_credentials(&t.agent_id)
            .await
            .map_err(|e| {
                AppError::Internal(format!(
                    "读取任务 agent（{}）配置/凭据失败: {e}——请到设置·智能体检查该 agent",
                    t.agent_id
                ))
            })?;
        let llm_provider = provider::create_provider(
            &creds.agent.provider,
            &creds.agent.model,
            creds.base_url.as_deref(),
            creds.agent.cache_prompt != 0,
        )
        .map_err(|e| {
            AppError::Internal(format!(
                "为任务 agent（{}，{}/{}）创建 provider 失败: {e}",
                creds.agent.name, creds.agent.provider, creds.agent.model
            ))
        })?;
        Ok::<_, AppError>((creds, llm_provider))
    };
    let (creds, llm_provider) = match pre.await {
        Ok(v) => v,
        Err(e) => {
            if scheduled {
                record_error_run(pool, t, None, &e.to_string()).await;
                advance_schedule(pool, t, &spec).await;
            }
            return Err(e);
        }
    };

    // --- 载体会话 + 单写者仲裁（忙 = 下轮重试，不算执行过） ---
    let conv = task::ensure_target_conversation(pool, t).await?;
    let chat_state = app.state::<ChatState>().inner().clone();
    let Ok(cancel_token) = chat_state.start(&conv.id) else {
        return Ok(ExecOutcome::Busy);
    };
    let conv_id_guard = conv.id.clone();
    let cancel_guard = scopeguard::guard((), |_| chat_state.unregister(&conv_id_guard));

    // --- 本轮无人值守预授权：实际起跑前重新读取，不能沿用排队时的旧档位。
    // 与手动会话授权分开，整轮结束/准备失败后随本轮句柄释放，无需撤销共享记忆。
    let global_registry = app
        .state::<std::sync::Arc<crate::harness::mcp::McpRegistry>>()
        .inner()
        .clone();
    let (preauth_mode, turn_tool_grants) =
        authorization::resolve_task_tool_grants(pool, &t.id, &global_registry).await?;
    tracing::info!(
        target: "ice_paw.scheduler",
        task_id = %t.id,
        conversation_id = %conv.id,
        mode = %preauth_mode,
        tool_count = turn_tool_grants.len(),
        "任务预授权已按最新设置应用，仅本轮有效"
    );

    // --- 执行记录（running；载体会话已确定） ---
    let run_id = Uuid::new_v4().to_string();
    task::insert_run(pool, &run_id, &t.id, &conv.id).await?;
    if let Some(accepted) = accepted.take() {
        let _ = accepted.send(Ok(()));
    }

    // --- 任务回合：双块物化（标注 + 正文），run_agent_turn 全链路 ---
    // content_text = prompt 原文（检索面即用户意图——relevance_query None 回落
    // content_text，P3 精神天然满足）；标注块披露「系统定时触发」非用户手打。
    let annotation = format!("[定时任务 · {}]", t.name);
    let blocks = vec![
        ContentBlock::Text { text: annotation },
        ContentBlock::Text {
            text: t.prompt.clone(),
        },
    ];
    let fallback = crate::harness::fallback_plan::production_fallback_plan(app, pool, &creds.agent);

    let result = session_runner::run_agent_turn_with_tool_grants(
        &TurnEnv {
            emitter: crate::harness::r#loop::emitter::tauri_emitter(app.clone(), conv.id.clone()),
            tool_app: Some(app.clone()),
            pool: pool.clone(),
            route_registry: app
                .state::<crate::harness::read_route::ReadRouteRegistry>()
                .inner(),
            chat_state: chat_state.clone(),
            global_registry,
            mcp_manager: std::sync::Arc::clone(
                app.state::<std::sync::Arc<crate::harness::mcp::McpServerManager>>()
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
            user_msg_id: Uuid::new_v4().to_string(),
            content_text: t.prompt.clone(),
            relevance_query: None,
            llm_blocks: blocks.clone(),
            persist_blocks: blocks,
            attach_db_inputs: Vec::new(),
            attach_file_inputs: Vec::new(),
            emit_user_blocks: false,
            incoming_source: None,
            sender_name: None,
            pre_materialized: false,
            tools_enabled: true,
            model_override: None,
            cancel_token: cancel_token.clone(),
            fallback,
        },
        turn_tool_grants,
    )
    .await;

    let done_rx = match result {
        Ok(rx) => rx,
        Err(e) => {
            // 发起失败：注销责任在 run_agent_turn 内部已处理（guard 未移交）
            let completion = TaskCompletion::start_failed(&e, cancel_token.is_cancelled());
            record_completion(pool, &t.id, &run_id, &conv.id, &completion).await?;
            if scheduled {
                advance_schedule(pool, t, &spec).await;
            }
            return Err(e);
        }
    };
    // 发起成功：注销责任移交 loop 的 RAII 守卫
    scopeguard::ScopeGuard::into_inner(cancel_guard);

    // --- 同步等完成，任务级占用继续持有至收尾结束 ---
    let completion = match done_rx.await {
        Ok(summary) => TaskCompletion::from_summary(summary, cancel_token.is_cancelled()),
        Err(_) => TaskCompletion::signal_lost(),
    };
    record_completion(pool, &t.id, &run_id, &conv.id, &completion).await?;
    if scheduled {
        advance_schedule(pool, t, &spec).await;
    }

    // --- 可选转发（MA-3 通道；失败披露进 run 记录，不掩盖） ---
    if let (Some(dst), Some(final_text)) = (&t.deliver_to_conv_id, completion.forward_text()) {
        let source = crate::harness::inbox::SourceInfo {
            conv_id: conv.id.clone(),
            conv_title: conv.title.clone(),
            agent_id: conv.agent_id.clone(),
            agent_name: creds.agent.name.clone(),
            project_id: conv.project_id.clone(),
        };
        let deliver_result = crate::harness::inbox::deliver(
            app, pool, &source, dst, final_text, false, false, false,
        )
        .await;
        let note = match deliver_result {
            Ok(_) => "\n[转发投递：已送达]".to_string(),
            Err(e) => format!("\n[转发投递失败：{e}]"),
        };
        let _ =
            sqlx::query("UPDATE task_runs SET summary = COALESCE(summary,'') || ? WHERE id = ?")
                .bind(&note)
                .bind(&run_id)
                .execute(pool)
                .await;
    }
    Ok(ExecOutcome::Ran)
}

/// 档位解析失败时的占位推进（interval 分钟后重试一次坏档位不再死循环）。
fn spec_placeholder(kind: &str, data: &str) -> SchedSpec {
    let _ = (kind, data);
    SchedSpec::Interval {
        minutes: MIN_INTERVAL_MINUTES,
    }
}

/// 推进调度：once → 完成禁用；其余 → 下一个时点。last_run_at 一并落。
async fn advance_schedule(pool: &SqlitePool, t: &ScheduledTaskRow, spec: &SchedSpec) {
    let next = next_run_after(spec, Local::now()).map(fmt_store);
    match task::schedule_next_if_current(pool, t, next.as_deref(), next.is_none().then_some(0))
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(target: "ice_paw.scheduler", task_id = %t.id,
                "执行期间任务计划已变，保留当前设置，不覆盖为旧计划");
        }
        Err(error) => {
            tracing::error!(target: "ice_paw.scheduler", task_id = %t.id, %error,
                "定时任务计划推进失败");
        }
    }
}

async fn record_error_run(
    pool: &SqlitePool,
    t: &ScheduledTaskRow,
    conv_id: Option<&str>,
    msg: &str,
) {
    let run_id = Uuid::new_v4().to_string();
    let _ = task::insert_run(pool, &run_id, &t.id, conv_id.unwrap_or("")).await;
    let _ = task::finish_run(pool, &run_id, "error", None, Some(msg)).await;
}

// =========================================================================
// 调度循环 + boot 扫尾
// =========================================================================

/// tick 扫描并串行执行 due 任务。撞忙任务不动 next_run，
/// 下一轮自然重试。
async fn sweep_due(app: &AppHandle, pool: &SqlitePool) {
    let now = task::utc_now_str();
    let due = match task::due_tasks(pool, &now).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(target: "ice_paw.scheduler", "due 扫描失败: {e}");
            return;
        }
    };
    for t in due {
        match execute_task(
            app,
            pool,
            &t,
            Trigger::Scheduled {
                due_at: t.next_run.clone(),
            },
        )
        .await
        {
            Ok(ExecOutcome::Ran | ExecOutcome::Skipped) => {}
            Ok(ExecOutcome::Busy) => {
                tracing::info!(
                    target: "ice_paw.scheduler",
                    task = %t.name,
                    "任务或载体会话正忙，本轮跳过（下一 tick 重试）"
                );
            }
            Err(e) => {
                // 预检/发起失败已在 execute_task 内记 error run + 推进 next
                tracing::warn!(target: "ice_paw.scheduler", task = %t.name, "任务执行失败: {e}");
            }
        }
    }
}

/// 调度主循环（lib.rs boot 挂点）。
pub fn spawn_scheduler(app: AppHandle, pool: SqlitePool) {
    tauri::async_runtime::spawn(async move {
        tracing::info!(target: "ice_paw.scheduler", "调度器已启动（tick {:?}）", TICK);
        loop {
            tokio::time::sleep(TICK).await;
            sweep_due(&app, &pool).await;
        }
    });
}

/// boot 扫尾：错过的任务按 miss_policy 分叉（补跑一次 / 记 missed 顺延）。
pub fn spawn_boot_sweep(app: AppHandle, pool: SqlitePool) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(BOOT_SWEEP_DELAY).await;
        let now = task::utc_now_str();
        let due = match task::due_tasks(&pool, &now).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(target: "ice_paw.scheduler", "boot 扫尾扫描失败: {e}");
                return;
            }
        };
        if due.is_empty() {
            return;
        }
        tracing::info!(target: "ice_paw.scheduler", "boot 扫尾：{} 个错过的定时任务", due.len());
        for t in due {
            if let Err(error) = execute_task(
                &app,
                &pool,
                &t,
                Trigger::Boot {
                    due_at: t.next_run.clone(),
                },
            )
            .await
            {
                tracing::warn!(target: "ice_paw.scheduler", task_id = %t.id, %error,
                    "启动补跑处理失败");
            }
        }
    });
}

fn manual_busy_error() -> AppError {
    AppError::Validation(
        "任务无法立即运行：任务正在准备、执行或收尾，或执行会话正在生成。请等待当前运行结束后重试；定时计划保持不变。".into(),
    )
}

/// 手动入口先占用任务；同一占用移交后台，直到完整执行结束才释放。
/// 等待“已接受”信号，使预检失败和会话撞忙也能同步回显给用户。
pub async fn run_now(app: AppHandle, pool: SqlitePool, task_id: String) -> AppResult<()> {
    let claimed =
        match execution_guard::admit(&pool, execution_guard::global(), &task_id, Trigger::Manual)
            .await?
        {
            Admission::Ready(claimed) => claimed,
            Admission::Busy => return Err(manual_busy_error()),
            Admission::Skipped => {
                return Err(AppError::NotFound {
                    resource: "scheduled_task",
                    id: task_id,
                })
            }
        };
    let (tx, rx) = tokio::sync::oneshot::channel();
    tauri::async_runtime::spawn(async move {
        let mut accepted = Some(tx);
        let outcome = execute_claimed(&app, &pool, claimed, &mut accepted).await;
        if let Some(reply) = accepted {
            let result = match outcome {
                Ok(ExecOutcome::Busy) => Err(manual_busy_error()),
                Ok(ExecOutcome::Skipped) => Err(AppError::Validation(
                    "任务未执行：任务状态已改变。请刷新任务列表后重试。".into(),
                )),
                Ok(ExecOutcome::Ran) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = &result {
                tracing::warn!(target: "ice_paw.scheduler", %task_id, %error,
                    "手动任务未能发起");
            }
            let _ = reply.send(result);
        } else if let Err(error) = outcome {
            tracing::warn!(target: "ice_paw.scheduler", %task_id, %error,
                "手动任务执行失败");
        }
    });
    rx.await.map_err(|_| {
        AppError::Internal("任务未确认发起：启动结果通道已关闭。请查看执行记录后重试。".into())
    })?
}

// =========================================================================
// 单元测试（调度解析纯函数）
// =========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn turn_summary(reason: &str, error: Option<&str>, text: &str) -> TurnSummary {
        TurnSummary {
            finish_reason: reason.into(),
            error: error.map(str::to_string),
            final_text: text.into(),
            rounds: 1,
            usage: None,
        }
    }

    #[test]
    fn only_normal_completions_can_forward_results() {
        for reason in ["stop", "end_turn"] {
            let completion =
                TaskCompletion::from_summary(turn_summary(reason, None, " result "), false);
            assert_eq!(completion.status, "done");
            assert_eq!(completion.forward_text(), Some("result"));
            assert!(completion.error.is_none());
        }
        for reason in [
            "length",
            "max_tokens",
            "budget_exceeded",
            "stuck",
            "doom_loop",
            "tool_use",
            "tool_calls",
            "abort",
            "aborted",
            "interrupted",
            "error",
            "stop_sequence",
            "future_reason",
            "",
        ] {
            let completion =
                TaskCompletion::from_summary(turn_summary(reason, None, "部分结果"), false);
            assert_eq!(completion.status, "error", "{reason}");
            assert_eq!(completion.text, "部分结果");
            assert!(completion.forward_text().is_none(), "{reason}");
            assert!(completion.error.as_deref().unwrap().contains("任务未完成"));
        }
        let empty = TaskCompletion::from_summary(turn_summary("stop", None, "  "), false);
        assert_eq!(empty.status, "done", "合法空输出不捏造执行错误");
        assert!(empty.forward_text().is_none());
        let unknown = TaskCompletion::from_summary(
            turn_summary("unknown sk-PRIVATE12345678", None, ""),
            false,
        );
        assert!(
            !unknown.finish_reason.contains("PRIVATE"),
            "日志中的未知终态也须脱敏"
        );
    }

    #[test]
    fn cancellation_requires_evidence_and_never_overrides_a_real_error() {
        let stopped = TaskCompletion::from_summary(turn_summary("abort", None, "部分结果"), true);
        assert_eq!(stopped.status, "stopped");
        assert_eq!(stopped.text, "部分结果");
        assert!(stopped.forward_text().is_none());
        for reason in ["abort", "stop"] {
            let failed = TaskCompletion::from_summary(
                turn_summary(
                    reason,
                    Some("authentication failed sk-PRIVATE12345678"),
                    "部分结果",
                ),
                true,
            );
            assert_eq!(failed.status, "error");
            assert!(failed.forward_text().is_none());
            assert!(failed
                .error
                .as_deref()
                .unwrap()
                .contains("authentication failed"));
            assert!(!failed.error.as_deref().unwrap().contains("PRIVATE"));
        }
        let unknown = TaskCompletion::from_summary(turn_summary("aborted", None, ""), true);
        assert_eq!(unknown.status, "error");
        let completed = TaskCompletion::from_summary(turn_summary("stop", None, "完成"), true);
        assert_eq!(
            completed.status, "done",
            "回合正常结束后到达的停止信号不反转已完成事实"
        );
        assert_eq!(
            TaskCompletion::start_failed(&AppError::Cancelled, true).status,
            "stopped"
        );
        assert_eq!(
            TaskCompletion::start_failed(&AppError::Cancelled, false).status,
            "error"
        );
        assert_eq!(TaskCompletion::signal_lost().status, "error");
        assert!(TaskCompletion::signal_lost().forward_text().is_none());
    }

    async fn task_test_pool() -> SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./src/db/migrations")
            .run(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO scheduled_tasks (id, name, agent_id, schedule_kind, schedule_data, prompt) VALUES ('task', '日报', 'agent', 'once', '{}', '生成日报')")
            .execute(&pool).await.unwrap();
        pool
    }

    #[tokio::test]
    async fn run_history_and_sidebar_preserve_true_status_reason_and_partial_output() {
        let pool = task_test_pool().await;
        let partial = "结果".repeat(RUN_SUMMARY_MAX);
        for (id, reason, cancelled, error, status) in [
            ("normal", "stop", false, None, "done"),
            ("cancel", "abort", true, None, "stopped"),
            ("budget", "budget_exceeded", false, None, "error"),
            ("provider", "abort", false, Some("连接失败"), "error"),
        ] {
            task::insert_run(&pool, id, "task", "conv").await.unwrap();
            let completion =
                TaskCompletion::from_summary(turn_summary(reason, error, &partial), cancelled);
            record_completion(&pool, "task", id, "conv", &completion)
                .await
                .unwrap();
            let runs = task::list_runs(&pool, "task", 20).await.unwrap();
            let row = runs.iter().find(|r| r.id == id).unwrap();
            assert_eq!(row.status, status);
            assert_eq!(
                row.summary.as_deref().unwrap().chars().count(),
                RUN_SUMMARY_MAX
            );
            assert_eq!(row.error, completion.error);
            assert!(row.finished_at.is_some());
            let recent = task::recent_runs(&pool, 20).await.unwrap();
            let sidebar = recent.iter().find(|r| r.run_id == id).unwrap();
            assert_eq!(sidebar.status, row.status);
            assert_eq!(sidebar.error, row.error);
            assert_eq!(sidebar.summary, row.summary);
            assert_eq!(completion.forward_text().is_some(), status == "done");
        }
    }

    #[tokio::test]
    async fn failed_result_persistence_blocks_the_forwarding_path() {
        let pool = task_test_pool().await;
        task::insert_run(&pool, "run", "task", "conv")
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER reject_run_result BEFORE UPDATE ON task_runs BEGIN SELECT RAISE(ABORT, 'write blocked'); END")
            .execute(&pool).await.unwrap();
        let completion = TaskCompletion::from_summary(turn_summary("stop", None, "结果"), false);
        let result = record_completion(&pool, "task", "run", "conv", &completion).await;
        assert!(result.is_err(), "执行器须在自动转发前收到落库错误");
        let runs = task::list_runs(&pool, "task", 1).await.unwrap();
        assert_eq!(runs[0].status, "running");
        assert!(runs[0].finished_at.is_none());
    }

    fn local(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap()
    }

    #[test]
    fn daily_next_run_crosses_midnight() {
        let spec = SchedSpec::Daily {
            time: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
        };
        // 09:30 当天已过 → 次日 09:00
        let next = next_run_after(&spec, local(2026, 9, 20, 9, 30)).unwrap();
        assert_eq!(next, local(2026, 9, 21, 9, 0));
        // 08:30 → 当天 09:00
        let next = next_run_after(&spec, local(2026, 9, 20, 8, 30)).unwrap();
        assert_eq!(next, local(2026, 9, 20, 9, 0));
    }

    #[test]
    fn weekly_picks_next_matching_weekday() {
        // 周一(0)/周三(2)/周五(4) 08:00；周四 10:00 出发 → 周五 08:00
        let spec = SchedSpec::Weekly {
            weekdays: vec![0, 2, 4],
            time: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
        };
        // 2026-09-17 是周四
        let next = next_run_after(&spec, local(2026, 9, 17, 10, 0)).unwrap();
        assert_eq!(next, local(2026, 9, 18, 8, 0)); // 周五
                                                    // 同日早于 08:00 → 当天（周四不在集 → 周五）
        let next = next_run_after(&spec, local(2026, 9, 17, 6, 0)).unwrap();
        assert_eq!(next, local(2026, 9, 18, 8, 0));
    }

    #[test]
    fn interval_is_clamped_to_minimum() {
        let spec = parse_spec("interval", r#"{"minutes":1}"#).unwrap();
        assert!(matches!(spec, SchedSpec::Interval { minutes: 10 }));
        // 从 10:00:00 出发 → 10:10:00（严格大于）
        let next = next_run_after(&spec, local(2026, 9, 20, 10, 0)).unwrap();
        assert_eq!(next, local(2026, 9, 20, 10, 10));
    }

    #[test]
    fn once_in_future_and_expired() {
        let spec = SchedSpec::Once(local(2026, 9, 21, 9, 0));
        assert!(next_run_after(&spec, local(2026, 9, 20, 9, 0)).is_some());
        assert!(next_run_after(&spec, local(2026, 9, 22, 9, 0)).is_none());
    }

    #[test]
    fn cron_expr_roundtrip() {
        // cron crate 为 6/7 域（含秒）：秒 分 时 日 月 周——本地时区解释（见实现注释）
        let spec = parse_spec("cron", r#"{"expr":"0 0 9 * * *"}"#).unwrap();
        let next = next_run_after(&spec, local(2026, 9, 20, 10, 0)).unwrap();
        assert_eq!(next, local(2026, 9, 21, 9, 0));
    }

    #[test]
    fn bad_payloads_rejected() {
        assert!(parse_spec("daily", "{bad json").is_err());
        assert!(parse_spec("daily", r#"{"time":"25:00"}"#).is_err());
        assert!(parse_spec("weekly", r#"{"weekdays":[],"time":"08:00"}"#).is_err());
        assert!(parse_spec("weekly", r#"{"weekdays":[7],"time":"08:00"}"#).is_err());
        assert!(parse_spec("cron", r#"{"expr":"not a cron"}"#).is_err());
        assert!(parse_spec("nope", "{}").is_err());
    }

    #[test]
    fn preview_returns_strictly_ascending() {
        let spec = parse_spec("daily", r#"{"time":"09:00"}"#).unwrap();
        let out = preview_next_runs(&spec, 3);
        assert_eq!(out.len(), 3);
        assert!(out[0] < out[1] && out[1] < out[2]);
    }
}
