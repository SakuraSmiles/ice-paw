//! `stream_loop` 辅助模块
//!
//! 从 `harness::loop_engine` 按职责拆分的子模块：
//!
//! - `context`：循环输入封装 — `LoopConfig`（不可变配置）+ `LoopContext`（配置 + 可变消息）
//! - `stuck_detect`：停滞检测
//!   - `compute_round_key()` — 计算本轮进度指纹 hash
//!   - `should_terminate_stuck()` — 判断是否连续 N 轮无进展
//! - `doom_detect`：doom_loop 检测（P10④）
//!   - `DoomLoopTracker` — 同工具+同错误签名连续失败计数（nudge / 终止）
//! - `token_usage`：多轮 usage 合成
//!   - `synthesize_usage()` — 合并多轮工具调用的 prompt/completion token
//! - `reason`：retry reason 分类
//!   - `classify_retry_reason()` — 将 AppError 映射为 retry reason 字符串
//! - `retry_round`：单轮流式 + 退避重试
//!   - `stream_with_retry()` — 带重试地拉取一轮 LLM 流，结果归类为 `RoundStreamResult`
//!     （B2-S3 起含降级链三拦截点，见其模块注释）
//! - `fallback`：降级链（B2）
//!   - `FallbackPlan` / `FallbackResolver` / `parse_fallback_ids()` — 链状态 +
//!     档位解析 trait + 行列解析（生产 resolver 在 commands::model_profile_cmd）
//!   - `fallback_trigger()` / `try_switch_model()` — 失败分类表 + 换档编排
//!     （跳档 / 换入档位运行时字段 / model_switch 事件 + chat:model-switched toast）
//!   - `apply_model_tier()` — 档位换入单点（模型五字段 + 档位视觉能力，三个换档点共用）
//! - `vision_view`：无视觉档位的请求视图（2026-12-18）
//!   - `non_vision_view()` — 请求出口闸：当前档位无视觉能力时，本次请求不含 Image 块
//! - `events`：loop 事件发射
//!   - `emit_intermediate_round_state()` — 发射中间 round-state 事件
//! - `termination`：终止收尾辅助（U3-5 ④ loop_engine 再拆）
//!   - `finalize_guard_logged()` — 终止守卫落盘 + assistant_message/message_discarded 事件镜像
//!   - `round_limit_warning()` / `budget_limit_warning()` — 纯软护栏提醒文案（纯函数）
//! - `doom_detect`：doom_loop 检测（P10④）
//!   - `scan_and_nudge()` — 阶段 E 出口扫描 tool_result + 注入 nudge（返回是否终止）
//!
//! 这些函数无业务副作用（`events` 仅 emit Tauri 事件），便于独立单元测试。

pub(crate) mod context;
pub(crate) mod doom_detect;
pub(crate) mod emitter;
pub(crate) mod events;
pub(crate) mod fallback;
pub(crate) mod reason;
pub(crate) mod retry_round;
pub(crate) mod stuck_detect;
pub(crate) mod termination;
pub(crate) mod token_usage;
pub(crate) mod vision_view;
pub(crate) mod turn_cost;
