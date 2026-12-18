//! `harness` — L2 Harness 层（Provider / ChatState / Loop / Tools / Observable）
//!
//! - W1.1：建壳占位模块
//! - W2.1–W2.3：provider/chat_state/tool_registry 迁入
//! - W3.x：budget/retry/stream_consumer/tool_executor
//! - W4.x：LoopBudget 集成
//! - W5.6：cleanup/error_mapping 从 commands/ 迁入
//! - REQ-XC-004：新增 batch_writer（流式写入批处理器）
//! - Phase 1: tool_registry → mcp + authority + scoring

pub mod agent_profile_migration;
pub mod approval_toast;
pub mod attachments;
pub mod authority;
pub mod auto_approve;
pub mod backfill;
pub mod batch_writer;
pub mod budget;
pub mod capabilities;
pub mod channel;
pub mod chat_state;
pub mod cleanup;
pub mod config_failure;
pub mod derive;
pub mod doc;
pub mod error_mapping;
pub mod event_log;
pub mod fallback_plan;
pub mod hooks;
pub mod inbox;
pub mod kb;
pub mod legacy_model_migration;
pub mod r#loop;
pub mod loop_engine;
pub mod mcp;
pub mod modal;
pub mod observable;
pub mod oneshot_registry;
pub mod profile_health;
pub mod profile_match;
pub mod profile_materialize;
pub mod proposal_guard;
pub mod proposal_registry;
pub mod provider;
#[cfg(test)]
mod read_path_bench;
pub mod read_route;
pub mod reconcile;
pub mod references;
pub mod retry;
pub mod router_dispatch;
pub mod router_config;
pub mod scheduler;
pub mod scoring;
pub mod session_runner;
#[cfg(test)]
mod session_runner_e2e;
pub mod steer;
pub mod stream_consumer;
pub mod summary_provider;
pub mod tool_executor;
pub mod vision;
