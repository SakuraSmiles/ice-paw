//! session_runner 全链路 e2e（清扫 S5）。
//!
//! 「发消息 → Pipeline → 落库 → 主循环（stream_loop）→ 工具执行 → 事件日志」
//! 的第一条真正端到端测试网。此前这条链焊死在 `AppHandle` 上，无法脱离 Tauri
//! 运行时驱动（tests/ 目录里只有 typed emitters 的脚本化测试）；S6 的
//! `LoopEmitter` 抽象 + S5 的 `MockProvider::ToolCallThenText` 场景让本文件用
//! 收集型 emitter + 无网络 mock 即可跑完整回合。
//!
//! 断言面（四层）：
//! 1. **消息行**：user / assistant / tool_result 行的 role、content、blocks
//! 2. **事件序**：session_events 的 kind 序 + seq 严格连续 + turn_id 全一致
//! 3. **UI 事件**：CollectEmitter 收到的瞬态事件（chat:start / chunk / tool-* / done）
//! 4. **TurnSummary**：delegate 完成信号（finish_reason / final_text / rounds）
//!
//! 场景矩阵：正常回合 / 空响应 / 限流重试中取消 / 预算触顶（显式硬上限）/
//! 流中取消（占位 discard）/ 工具轮（tool_use ↔ tool_execution ↔ tool_result 配对）/
//! 零事件旧行会话（Phase 2B legacy 读路径退役的行为锁定）。
//!
//! 基建照抄 tests/session_event_log_e2e.rs（in-memory SQLite + migrate! + 种子行）；
//! 须放 src/ 内部——`run_agent_turn` 是 pub(crate)，tests/ 目录拿不到。

use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::db::models::{ConversationRow, HookConfig};
use crate::db::repo;
use crate::error::{AppError, AppResult};
use crate::harness::chat_state::CancellationToken;
use crate::harness::mcp::client::McpClient;
use crate::harness::mcp::{McpRegistry, McpServerManager};
use crate::harness::provider::mock::{MockProvider, MockScenario};
use crate::harness::r#loop::emitter::LoopEmitter;
use crate::harness::r#loop::fallback::{
    effective_output_cap, FallbackPlan, FallbackResolver, ResolvedModel,
};
use crate::harness::read_route::ReadRouteRegistry;
use crate::harness::session_runner::{run_agent_turn, AgentTurnInput, TurnEnv};
use crate::harness::tool_executor::ToolAuthRegistry;
use crate::infra::protocol::ContentBlock;

// =========================================================================
// 基建
// =========================================================================

/// 注：in-memory SQLite 每连接各一个库，pool 必须 max_connections(1)。
async fn fresh_pool() -> SqlitePool {
    let opts = SqliteConnectOptions::from_str("sqlite::memory:")
        .expect("valid sqlite url")
        .create_if_missing(true)
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .expect("connect in-memory sqlite")
}

/// 种子：agent-1（extra_params 可注入 max_total_tokens 等）+ conv-e（kind 默认 chat）。
async fn seeded_pool(extra_params: &str) -> SqlitePool {
    let pool = fresh_pool().await;
    sqlx::migrate!("./src/db/migrations")
        .run(&pool)
        .await
        .expect("migrations");
    sqlx::query(
        "INSERT INTO agents (id, name, provider, model, system_prompt, api_key_ref,
             temperature, max_tokens, extra_params, sort_order, cache_prompt)
         VALUES ('agent-1', 'e2e', 'anthropic', 'glm-5.2', '', '', 0.7, 1024, ?, 0, 0)",
    )
    .bind(extra_params)
    .execute(&pool)
    .await
    .expect("seed agent");
    sqlx::query(
        "INSERT INTO conversations (id, agent_id, title) VALUES ('conv-e', 'agent-1', 'e2e')",
    )
    .execute(&pool)
    .await
    .expect("seed conversation");
    pool
}

/// 收集型 LoopEmitter（S6 测试实现）：瞬态 UI 事件全量入 Vec，on_loop_exit 计数。
#[derive(Clone, Default)]
struct CollectEmitter {
    events: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    exits: Arc<std::sync::atomic::AtomicU32>,
}

impl LoopEmitter for CollectEmitter {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        self.events
            .lock()
            .expect("emitter lock")
            .push((event.to_string(), payload));
    }
    fn on_loop_exit(&self) {
        self.exits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl CollectEmitter {
    /// 收到的 UI 事件名序列（断言序用）。
    fn names(&self) -> Vec<String> {
        self.events
            .lock()
            .expect("emitter lock")
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }
}

/// 内存 echo 工具（授权级别 Always——e2e 不走弹窗）。
struct EchoTool;

#[async_trait]
impl McpClient for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "回显参数（e2e 测试工具）"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"msg": {"type": "string"}},
            "required": ["msg"]
        })
    }
    async fn execute(&self, args: &str) -> AppResult<String> {
        Ok(format!("echo: {args}"))
    }
}

/// 内存恒败工具（doom_loop e2e 用）：每次执行都失败，且错误首行是稳定
/// 家族前缀（「always_fail 恒败」）——同签名连败正是 doom_detect 的靶形态。
struct AlwaysFailTool;

#[async_trait]
impl McpClient for AlwaysFailTool {
    fn name(&self) -> &str {
        "always_fail"
    }
    fn description(&self) -> &str {
        "恒败工具（e2e 测试工具，doom_loop 场景）"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"x": {"type": "integer"}},
            "required": ["x"]
        })
    }
    async fn execute(&self, _args: &str) -> AppResult<String> {
        Err(crate::error::AppError::Validation(
            "always_fail 恒败: e2e 固定错误（模拟弱模型反复撞同一失败）".into(),
        ))
    }
}

/// 一次 e2e 回合的驱动器：env + 输入 + 完成信号。
struct TurnFixture {
    pool: SqlitePool,
    emitter: CollectEmitter,
    mock: Arc<MockProvider>,
    user_msg_id: String,
    cancel: CancellationToken,
    rx: tokio::sync::oneshot::Receiver<crate::harness::session_runner::TurnSummary>,
}

/// 跑一个完整回合（tools=false 时全局注册表为空）。
async fn run_turn(scenario: MockScenario, tools: bool, extra_params: &str) -> TurnFixture {
    let pool = seeded_pool(extra_params).await;
    run_turn_on(pool, scenario, tools).await
}

/// 在**已有库**上跑一个完整回合（调用方先注入自定义形态——如零事件旧行——
/// 再驱动回合，验证读路径对存量数据的反应）。
async fn run_turn_on(pool: SqlitePool, scenario: MockScenario, tools: bool) -> TurnFixture {
    let mut map = std::collections::HashMap::new();
    if tools {
        map.insert("echo".to_string(), Arc::new(EchoTool) as Arc<dyn McpClient>);
    }
    run_turn_with_map(pool, scenario, map).await
}

/// 带自定义工具集跑一个完整回合（doom_loop 等场景注册恒败工具用）。
async fn run_turn_with_map(
    pool: SqlitePool,
    scenario: MockScenario,
    map: std::collections::HashMap<String, Arc<dyn McpClient>>,
) -> TurnFixture {
    run_turn_core(
        pool,
        Arc::new(MockProvider::new("mock-model", scenario)),
        map,
        FallbackPlan::empty(),
    )
    .await
}

/// 任意主 provider + 降级链跑一个完整回合（B2-S4 换档 e2e）：主 mock 与链由
/// 调用方组装——对主/备用 provider 的 Arc 克隆共享调用计数，断言无需经 fixture。
async fn run_turn_core(
    pool: SqlitePool,
    mock: Arc<MockProvider>,
    map: std::collections::HashMap<String, Arc<dyn McpClient>>,
    fallback: FallbackPlan,
) -> TurnFixture {
    let text = vec![ContentBlock::text("hello")];
    run_turn_with_blocks(pool, mock, map, fallback, text.clone(), text).await
}

/// [`run_turn_core`] 的可定制形态：本回合用户消息的 LLM 视图块与落库块由调用方给
/// （换档后视觉适配的回归锁要构造「用户发图 + 视觉主档」的回合）。
async fn run_turn_with_blocks(
    pool: SqlitePool,
    mock: Arc<MockProvider>,
    map: std::collections::HashMap<String, Arc<dyn McpClient>>,
    fallback: FallbackPlan,
    llm_blocks: Vec<ContentBlock>,
    persist_blocks: Vec<ContentBlock>,
) -> TurnFixture {
    let emitter = CollectEmitter::default();
    let cancel = CancellationToken::new();

    let conv: ConversationRow = repo::conversation::get_by_id(&pool, "conv-e")
        .await
        .expect("seed conv");
    let agent = repo::agent::get_by_id(&pool, "agent-1")
        .await
        .expect("seed agent");

    let tools = !map.is_empty();
    let global_registry = Arc::new(McpRegistry::from_map(map));

    let user_msg_id = uuid::Uuid::new_v4().to_string();

    let route_registry = ReadRouteRegistry::new();
    let env = TurnEnv {
        emitter: Arc::new(emitter.clone()),
        tool_app: None,
        pool: pool.clone(),
        route_registry: &route_registry,
        chat_state: crate::harness::chat_state::ChatState::new(),
        global_registry,
        mcp_manager: Arc::new(McpServerManager::new()),
        auth_registry: ToolAuthRegistry::new(),
        auth_sessions: crate::harness::authority::AuthSessionRegistry::new(),
    };
    let input = AgentTurnInput {
        conv,
        agent,
        hooks: HookConfig::new(),
        word_style_profile: None,
        provider: mock.clone(),
        api_key: "e2e-key".into(),
        user_msg_id: user_msg_id.clone(),
        content_text: "hello".into(),
        relevance_query: None,
        llm_blocks,
        persist_blocks,
        attach_db_inputs: Vec::new(),
        attach_file_inputs: Vec::new(),
        emit_user_blocks: false,
        incoming_source: None,
        sender_name: None,
        pre_materialized: false,
        tools_enabled: tools,
        model_override: None,
        cancel_token: cancel.clone(),
        fallback,
    };
    let rx = run_agent_turn(&env, input).await.expect("turn spawn 失败");
    TurnFixture {
        pool,
        emitter,
        mock,
        user_msg_id,
        cancel,
        rx,
    }
}

/// 带护栏地等待完成信号（默认 30s——重试退避等场景留足余量）。
/// 借用 fx：rx 单独 move 进 await，调用方保留 pool/emitter/mock 继续断言。
async fn finish(fx: &mut TurnFixture) -> crate::harness::session_runner::TurnSummary {
    let rx = std::mem::replace(&mut fx.rx, tokio::sync::oneshot::channel().1);
    tokio::time::timeout(Duration::from_secs(30), rx)
        .await
        .expect("完成信号超时")
        .expect("完成信号 sender 被 drop")
}

/// 会话消息行（rowid 升序）。
async fn message_rows(pool: &SqlitePool) -> Vec<crate::db::models::MessageRow> {
    repo::message::list_by_conversation(pool, "conv-e", None, None)
        .await
        .expect("list messages")
}

/// 会话事件行（seq 升序）。
async fn event_rows(pool: &SqlitePool) -> Vec<crate::db::models::SessionEventRow> {
    repo::session_event::list_by_session(pool, "conv-e", None)
        .await
        .expect("list events")
}

fn kinds(rs: &[crate::db::models::SessionEventRow]) -> Vec<&str> {
    rs.iter().map(|r| r.kind.as_str()).collect()
}

/// 事件序不变式：seq 从 1 严格连续 + turn_id 全一致（== user_msg_id）。
fn assert_event_invariants(rs: &[crate::db::models::SessionEventRow], user_msg_id: &str) {
    for (i, r) in rs.iter().enumerate() {
        assert_eq!(
            r.seq,
            (i + 1) as i64,
            "seq 应从 1 严格连续: {:?}",
            kinds(rs)
        );
        assert_eq!(
            r.turn_id.as_deref(),
            Some(user_msg_id),
            "turn_id 应全为 user_msg_id（seq={} kind={}）",
            r.seq,
            r.kind
        );
    }
}

fn blocks_of(row: &crate::db::models::MessageRow) -> Vec<ContentBlock> {
    serde_json::from_str(&row.content_blocks).expect("content_blocks 反序列化")
}

// =========================================================================
// 场景 1：正常回合 —— 消息行 + 事件序 + TurnSummary
// =========================================================================

#[tokio::test]
async fn normal_round_persists_and_signals() {
    let mut fx = run_turn(MockScenario::NormalReply, false, "{}").await;
    let summary = finish(&mut fx).await;

    // TurnSummary（delegate 完成信号的数据面）
    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(summary.final_text, "Hello from MockProvider");
    assert_eq!(summary.rounds, 1, "单轮文本回合 rounds=1");
    let usage = summary.usage.expect("NormalReply 附带 usage");
    assert_eq!(usage.prompt_tokens, 10);
    assert_eq!(usage.completion_tokens, 4);

    // 消息行：user(hello) + assistant(全文)
    let rows = message_rows(&fx.pool).await;
    assert_eq!(rows.len(), 2, "应恰有 user + assistant 两行");
    assert_eq!(rows[0].role, "user");
    assert_eq!(rows[0].content, "hello");
    assert_eq!(rows[1].role, "assistant");
    assert_eq!(rows[1].content, "Hello from MockProvider");

    // 事件序：user_message → turn_context → assistant_message → turn_ended
    // → context_breakdown（③ 可观测化：wrapper 在 inner 返回后落库，故恒在末位）
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "assistant_message",
            "turn_ended",
            "context_breakdown",
        ],
        "正常回合的事件 kind 序"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
    let ended: crate::harness::event_log::TurnEndedPayload =
        serde_json::from_str(&events[3].payload).expect("turn_ended payload");
    assert_eq!(ended.termination, "stop");

    // UI 事件：start → chunk → done(stop)；无工具/重试事件
    let names = fx.emitter.names();
    assert!(names.contains(&"chat:start".to_string()));
    assert!(names.contains(&"chat:chunk".to_string()));
    assert!(
        names.contains(&"chat:done".to_string()),
        "应含终态 chat:done: {names:?}"
    );
    // W2.4：stream_loop 返回后还有一条终态 round-state（行为快照——最后一条是它）
    assert_eq!(names.last().map(String::as_str), Some("chat:round-state"));
    assert!(!names.iter().any(|n| n.starts_with("chat:tool-")));
    assert!(!names.contains(&"chat:retrying".to_string()));
    // on_loop_exit 恰两次 = S6 双保险设计快照：finalize 内 cleanup() 一次 +
    // spawn 任务的 RAII Drop 守卫一次（生产侧对应 ChatState 注销，幂等）
    assert_eq!(
        fx.emitter.exits.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "正常收尾 on_loop_exit 应为 finalize + RAII 守卫共两次"
    );
}

// =========================================================================
// 场景 2：空响应 —— LLM 沉默时回合仍完整收尾（行为快照）
// =========================================================================

#[tokio::test]
async fn empty_response_turn_ends_with_stop() {
    let mut fx = run_turn(MockScenario::EmptyResponse, false, "{}").await;
    let summary = finish(&mut fx).await;

    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(summary.final_text, "");

    let rows = message_rows(&fx.pool).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].role, "assistant");
    assert_eq!(
        rows[1].content, "",
        "空响应的 assistant 行为空（当前行为快照）"
    );

    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "assistant_message",
            "turn_ended"
        ],
        "空响应也走完整事件序（assistant_message 空内容）"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
}

// =========================================================================
// 场景 3：限流重试中取消 —— retrying 事件 + abort 收尾
// =========================================================================

#[tokio::test]
async fn rate_limited_retry_cancelled_mid_backoff() {
    let mut fx = run_turn(MockScenario::RateLimited, false, "{}").await;

    // 300ms 后取消（正处第 1 次退避 sleep(1s) 中）
    let token = fx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
    });
    let summary = finish(&mut fx).await;

    assert_eq!(summary.finish_reason, "abort");
    assert_eq!(summary.rounds, 0, "未成功产出任何轮");

    // 事件序：无 assistant_message（零产出），直接 turn_ended(abort)
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec!["user_message", "turn_context", "turn_ended"],
        "重试中取消的事件 kind 序"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
    let ended: crate::harness::event_log::TurnEndedPayload =
        serde_json::from_str(&events[2].payload).expect("turn_ended payload");
    assert_eq!(ended.termination, "abort");

    // UI：chat:retrying 已发出（至少一次），终态 chat:done(abort)
    let names = fx.emitter.names();
    assert!(
        names.contains(&"chat:retrying".to_string()),
        "退避期间应 emit chat:retrying: {names:?}"
    );
    assert!(
        names.contains(&"chat:done".to_string()),
        "应含终态 chat:done: {names:?}"
    );
}

// =========================================================================
// 场景 4：预算触顶（显式硬上限）—— S8-4 后语义：先收尾轮再终止
// =========================================================================

#[tokio::test]
async fn explicit_budget_cap_terminates_with_guidance() {
    // NormalReply 的 usage(prompt=10+completion=4=14) > 显式上限 1；
    // 显式 max_total_tokens → 续期额度 0。
    // S8-4（2026-08-21）：触顶不再硬停——先给 +4096 收尾额度并注入收尾指令，
    // Mock 的后续回复为正常文本 → 收尾轮自然完成（finish_reason=stop，
    // 模型输出收尾总结）。这正是 S8-4 的设计行为：给 agent 一次收尾发言权。
    let mut fx = run_turn(
        MockScenario::NormalReply,
        false,
        r#"{"max_total_tokens":1}"#,
    )
    .await;
    let summary = finish(&mut fx).await;

    assert_eq!(
        summary.finish_reason, "stop",
        "S8-4：触顶先走收尾轮（+4096 额度注入收尾指令），Mock 正常回文本 → 自然 stop"
    );

    // 守卫语义快照：本轮有真实文本（NormalReply）→ fallback 被忽略、
    // 保留模型文本（fallback 只救「无 Text 的纯 tool_use/thinking-only 轮」）
    assert_eq!(
        summary.final_text, "Hello from MockProvider",
        "有真实文本时 budget fallback 不抢占: {}",
        summary.final_text
    );

    let rows = message_rows(&fx.pool).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].role, "assistant");
    assert_eq!(rows[1].content, "Hello from MockProvider");

    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "assistant_message",
            "turn_ended",
            "context_breakdown",
        ],
        "预算触顶的事件 kind 序"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
    let ended: crate::harness::event_log::TurnEndedPayload =
        serde_json::from_str(&events[3].payload).expect("turn_ended payload");
    // S8-4：触顶走收尾轮后自然完成 → termination=stop（收尾轮有真实文本输出）
    assert_eq!(ended.termination, "stop");

    // UI：终态 chat:budget + chat:done(budget_exceeded)
    let names = fx.emitter.names();
    assert!(names.contains(&"chat:budget".to_string()));
    assert!(
        names.contains(&"chat:done".to_string()),
        "应含终态 chat:done: {names:?}"
    );
}

// =========================================================================
// 场景 5：流中取消 —— 占位行 discard + abort 收尾
// =========================================================================

#[tokio::test]
async fn cancel_mid_stream_discards_placeholder() {
    let mut fx = run_turn(MockScenario::Timeout, false, "{}").await;

    // 150ms 后取消（Timeout 场景挂起中，cancel 后 yield Done{abort}）
    let token = fx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        token.cancel();
    });
    let summary = finish(&mut fx).await;

    assert_eq!(summary.finish_reason, "abort");

    // 事件序：无产出的空占位 → message_discarded（对账无「零事件行」）
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "message_discarded",
            "turn_ended"
        ],
        "流中取消的事件 kind 序（占位 discard）"
    );
    assert_event_invariants(&events, &fx.user_msg_id);

    // assistant 占位行已删，只剩 user 行
    let rows = message_rows(&fx.pool).await;
    assert_eq!(rows.len(), 1, "空占位应被删除");
    assert_eq!(rows[0].role, "user");
}

// =========================================================================
// 场景 6：工具轮 —— tool_use ↔ tool_execution ↔ tool_result 配对 + 二轮收尾
// =========================================================================

#[tokio::test]
async fn tool_round_pairs_use_execution_result() {
    let mut fx = run_turn(
        MockScenario::ToolCallThenText {
            tool_name: "echo".into(),
            arguments: r#"{"msg":"hi"}"#.into(),
        },
        true,
        "{}",
    )
    .await;
    let summary = finish(&mut fx).await;

    // 二轮收尾：工具轮 + 文本轮
    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(summary.final_text, "Tool finished. Final answer from mock.");
    assert_eq!(summary.rounds, 2, "工具轮 + 收尾轮 = 2");
    assert_eq!(fx.mock.call_count(), 2, "provider 应被调用两次");

    // 消息行：user / assistant(tool_use) / user(tool_result) / assistant(终答)
    let rows = message_rows(&fx.pool).await;
    assert_eq!(
        rows.len(),
        4,
        "四行消息: {:#?}",
        rows.iter().map(|r| &r.role).collect::<Vec<_>>()
    );
    assert_eq!(rows[0].role, "user");
    assert_eq!(rows[1].role, "assistant");
    let asst1 = blocks_of(&rows[1]);
    match asst1
        .iter()
        .find(|b| matches!(b, ContentBlock::ToolUse { .. }))
    {
        Some(ContentBlock::ToolUse { id, name, input }) => {
            assert_eq!(id, "mock_tool_call_1");
            assert_eq!(name, "echo");
            assert_eq!(input, r#"{"msg":"hi"}"#);
        }
        other => panic!("assistant 首轮 blocks 应含 ToolUse: {other:?}"),
    }
    assert_eq!(
        rows[2].role, "user",
        "tool_result 须在 user 消息里（Anthropic 协议）"
    );
    match blocks_of(&rows[2]).first() {
        Some(ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        }) => {
            assert_eq!(tool_use_id, "mock_tool_call_1");
            assert_eq!(content, r#"echo: {"msg":"hi"}"#);
            assert_eq!(*is_error, Some(false));
        }
        other => panic!("tool_result 行 blocks 应为 ToolResult: {other:?}"),
    }
    assert_eq!(rows[3].role, "assistant");
    assert_eq!(rows[3].content, "Tool finished. Final answer from mock.");

    // 事件序：两轮 assistant_message 中间夹 tool_execution + tool_result_message
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "assistant_message",
            "tool_execution",
            "tool_result_message",
            "assistant_message",
            "turn_ended",
            "context_breakdown",
        ],
        "工具轮的事件 kind 序"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
    // 配对：tool_execution.tool_use_id 指向 mock 工具调用 id
    let exec: crate::harness::event_log::ToolExecutionPayload =
        serde_json::from_str(&events[3].payload).expect("tool_execution payload");
    assert_eq!(exec.tool_use_id.as_deref(), Some("mock_tool_call_1"));
    assert_eq!(exec.tool_name, "echo");
    assert_eq!(exec.result.as_deref(), Some(r#"echo: {"msg":"hi"}"#));

    // UI：工具流事件 + 二轮占位 + 终态
    let names = fx.emitter.names();
    for expected in [
        "chat:tool-call-start",
        "chat:tool-call-delta",
        "chat:tool-call-end",
        "chat:tool-result",
        "chat:assistant-start",
    ] {
        assert!(
            names.contains(&expected.to_string()),
            "UI 事件应含 {expected}: {names:?}"
        );
    }
    assert!(
        names.contains(&"chat:done".to_string()),
        "应含终态 chat:done: {names:?}"
    );
}

// =========================================================================
// 场景 6b：doom_loop 恒败连击 —— D15 八波⑤ nudge 逐次注入（3/4/5）+ 终止
//
// 形态：模型无视失败连续调同一工具（ToolCallRepeat）× 恒败工具。
// 预期：streak 3/4/5 各注入一次 nudge（3 次，其中 4/5 带升级段——`>=` 修复前
// 只有 streak 3 的一次）；streak 6 触发 TERMINATE_AT → finish_reason=doom_loop，
// 第 7 次调用永不发生。
// =========================================================================

#[tokio::test]
async fn doom_loop_constant_failure_nudges_each_time_then_terminates() {
    let pool = seeded_pool("{}").await;
    let mut map = std::collections::HashMap::new();
    map.insert(
        "always_fail".to_string(),
        Arc::new(AlwaysFailTool) as Arc<dyn McpClient>,
    );
    let mut fx = run_turn_with_map(
        pool,
        MockScenario::ToolCallRepeat {
            tool_name: "always_fail".into(),
            // {round} 占位：每轮参数不同（stuck 轮指纹随之变化，抢不走
            // doom_loop 的戏——这正是 doom_detect 相对 stuck_detect 的靶形态）
            arguments: r#"{"x":{round}}"#.into(),
            times: 7,
        },
        map,
    )
    .await;
    let summary = finish(&mut fx).await;

    assert_eq!(summary.finish_reason, "doom_loop", "连败 6 次须终止回合");
    assert_eq!(
        fx.mock.call_count(),
        6,
        "TERMINATE_AT=6：第 7 次调用在终止后才不会发生"
    );

    let events = event_rows(&fx.pool).await;
    // 恒败执行审计：6 条全部 is_error
    let fail_execs: Vec<&crate::db::models::SessionEventRow> = events
        .iter()
        .filter(|r| r.kind == "tool_execution")
        .collect();
    assert_eq!(fail_execs.len(), 6, "6 轮恒败各留一条 tool_execution 审计");
    for e in &fail_execs {
        let p: serde_json::Value = serde_json::from_str(&e.payload).expect("payload");
        assert_eq!(p["is_error"], true, "恒败工具的审计行全部 is_error");
        assert_eq!(p["tool_name"], "always_fail");
    }

    // nudge 注入审计：hook_injected(point=doom_loop_nudge) 恰 3 次（streak 3/4/5）
    let nudges: Vec<&crate::db::models::SessionEventRow> = events
        .iter()
        .filter(|r| r.kind == "hook_injected")
        .collect();
    assert_eq!(
        nudges.len(),
        3,
        "`>=` 升级（D15 前 `==` 只注入 1 次）：连败 3/4/5 各一次"
    );
    for (i, e) in nudges.iter().enumerate() {
        let p: serde_json::Value = serde_json::from_str(&e.payload).expect("payload");
        assert_eq!(
            p["point"], "doom_loop_nudge",
            "注入点不变（skip 事件零迁移）"
        );
        let streak = 3 + i;
        let prompt = p["prompt"].as_str().expect("prompt 文本");
        assert!(
            prompt.contains(&format!("已连续 {streak} 次以同类方式失败")),
            "第 {i} 条 nudge 须报实际连败数 {streak}: {prompt}"
        );
        let escalated = streak > 3;
        assert_eq!(
            prompt.contains("[升级指令]"),
            escalated,
            "streak={streak} {}升级段",
            if escalated { "须带" } else { "不带" }
        );
    }

    // 落库的 tool_result 行：nudge 文案进了模型可见内容（下轮历史）——
    // [System] 出现 3 次、其中带升级段的 2 次（streak 6 走终止分支无 nudge）
    let rows = message_rows(&fx.pool).await;
    let mut system_nudges = 0;
    let mut escalated = 0;
    for row in &rows {
        for block in blocks_of(row) {
            if let ContentBlock::ToolResult { content, .. } = block {
                if content.contains("[System]") {
                    system_nudges += 1;
                    if content.contains("[升级指令]") {
                        escalated += 1;
                    }
                }
            }
        }
    }
    assert_eq!(
        system_nudges, 3,
        "三轮 nudge 追加进 tool_result 内容（模型下一轮可见）"
    );
    assert_eq!(escalated, 2, "streak 4/5 两轮带升级段");

    assert_event_invariants(&events, &fx.user_msg_id);
    let names = fx.emitter.names();
    assert!(
        names.contains(&"chat:done".to_string()),
        "应含终态 chat:done: {names:?}"
    );
}

// =========================================================================
// 场景 6c：工具轮数纯软护栏（B1 续期废除）—— 触顶不硬停不续期 e2e。
//
// 形态：不设 tool_max_rounds（默认 50 纯软护栏），echo 恒成功 × {round}
// 占位参数逐轮变化（stuck 轮指纹随之变化；恒成功 doom 无连败可记——
// 两检测都不干扰）。第 45 轮 ≥90% 提前提醒一次、第 50 轮触顶注入
// round_limit_warning 一次，然后继续跑到文本收尾。
// 预期：零 chat:rounds-renewed（续期通道废除）+ turn_ended.rounds = 53
// （52 工具轮 + 1 文本轮）+ chat:done payload rounds 同值 + hook_injected
// (point=before_llm) 含「即将用尽」与「已达工具调用轮数上限」各一次。
// =========================================================================

#[tokio::test]
async fn tool_rounds_soft_guardrail_no_hard_stop() {
    let pool = seeded_pool("{}").await;
    let mut map = std::collections::HashMap::new();
    map.insert("echo".to_string(), Arc::new(EchoTool) as Arc<dyn McpClient>);
    let mut fx = run_turn_with_map(
        pool,
        MockScenario::ToolCallRepeat {
            tool_name: "echo".into(),
            arguments: r#"{"msg":"r{round}"}"#.into(),
            times: 52,
        },
        map,
    )
    .await;
    let summary = finish(&mut fx).await;

    assert_eq!(
        summary.finish_reason, "stop",
        "纯软护栏触顶后文本收尾，非 tool_use 终止"
    );
    assert_eq!(summary.rounds, 53, "52 工具轮 + 1 文本轮");
    assert_eq!(fx.mock.call_count(), 53);

    // UI：零 chat:rounds-renewed（续期通道已随纯软护栏废除）
    let renewed: Vec<serde_json::Value> = fx
        .emitter
        .events
        .lock()
        .expect("emitter lock")
        .iter()
        .filter(|(n, _)| n == "chat:rounds-renewed")
        .map(|(_, p)| p.clone())
        .collect();
    assert!(renewed.is_empty(), "续期事件应已废除: {renewed:?}");

    // 事实承载：turn_ended.rounds 落库 + chat:done.rounds 同源同值（单一真相）
    let events = event_rows(&fx.pool).await;
    assert_event_invariants(&events, &fx.user_msg_id);
    let ended: crate::harness::event_log::TurnEndedPayload = serde_json::from_str(
        &events
            .iter()
            .find(|r| r.kind == "turn_ended")
            .expect("turn_ended 事件")
            .payload,
    )
    .expect("turn_ended payload");
    assert_eq!(ended.termination, "stop");
    assert_eq!(ended.rounds, 53, "turn_ended.rounds 落库值");

    let done: Vec<serde_json::Value> = fx
        .emitter
        .events
        .lock()
        .expect("emitter lock")
        .iter()
        .filter(|(n, _)| n == "chat:done")
        .map(|(_, p)| p.clone())
        .collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["finish_reason"], "stop");
    assert_eq!(done[0]["rounds"], 53, "chat:done payload 带 rounds");

    // 软护栏提醒注入审计：hook_injected(point=before_llm) 恰 2 次——≥90% 提前提醒
    // 与触顶提醒各一次（各只提醒一次，不逐轮轰炸）
    let injections: Vec<&crate::db::models::SessionEventRow> = events
        .iter()
        .filter(|r| r.kind == "hook_injected")
        .collect();
    assert_eq!(injections.len(), 2, "提前提醒 + 触顶提醒各一次: {injections:?}");
    let prompts: Vec<String> = injections
        .iter()
        .map(|e| {
            let p: serde_json::Value = serde_json::from_str(&e.payload).expect("payload");
            assert_eq!(p["point"], "before_llm", "轮数护栏走 BeforeLlm 注入点");
            p["prompt"].as_str().expect("prompt 文本").to_string()
        })
        .collect();
    assert!(
        prompts.iter().any(|s| s.contains("即将用尽")),
        "应含 ≥90% 提前提醒: {prompts:?}"
    );
    assert!(
        prompts.iter().any(|s| s.contains("已达工具调用轮数上限")),
        "应含触顶提醒: {prompts:?}"
    );
}

// =========================================================================
// 场景 7：零事件旧行会话 —— Phase 2B legacy 读路径退役的行为锁定。
//
// 形态：会话有 pre-Phase-0 旧行（无事件），boot backfill 未覆盖的残留
// （如 backfill 后 SQLite 异常降级）。退役后这是**降级但诚实**的行为：
// 派生历史为空 → LLM 看不到旧行 → 回合照常完成；旧行本身不动
// （前端 list_messages 照常显示）；下次 boot 会被 backfill 捕获自愈。
// =========================================================================

/// 预置零事件旧行（不经事件日志的裸行——pre-Phase-0 形态）。
async fn seed_legacy_rows_without_events(pool: &SqlitePool) {
    for (id, role, text) in [
        ("old-u", "user", "旧问题"),
        ("old-a", "assistant", "旧回答"),
    ] {
        repo::message::create(
            pool,
            id,
            &crate::db::models::NewMessage {
                conversation_id: "conv-e".into(),
                role: role.into(),
                content: text.into(),
                token_count: None,
                error: None,
                model: None,
            },
        )
        .await
        .expect("seed legacy row");
        let blocks = serde_json::to_string(&[ContentBlock::text(text)]).unwrap();
        repo::message::update_content_blocks(pool, id, &blocks)
            .await
            .expect("seed legacy blocks");
    }
}

#[tokio::test]
async fn legacy_rows_without_events_yield_empty_history_but_turn_completes() {
    let pool = seeded_pool("{}").await;
    seed_legacy_rows_without_events(&pool).await;
    let mut fx = run_turn_on(pool, MockScenario::NormalReply, false).await;
    let summary = finish(&mut fx).await;

    // 回合照常完成（不 panic、不 Err——降级是「缺历史」不是「崩」）
    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(summary.final_text, "Hello from MockProvider");

    // 最硬证据：LLM 实际收到的 messages 里**没有**旧行（派生历史为空），
    // 只有本轮输入（system 前缀 + user("hello")）。
    let received = fx.mock.received_messages();
    assert_eq!(received.len(), 1, "NormalReply 单次调用");
    let texts: Vec<String> = received[0].iter().map(|m| m.content_text()).collect();
    assert!(
        !texts
            .iter()
            .any(|t| t.contains("旧问题") || t.contains("旧回答")),
        "零事件旧行不应进入 LLM 历史: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("hello")),
        "本轮输入应在: {texts:?}"
    );

    // 旧行原样保留（前端 list_messages 路径不受读路径退役影响）
    let rows = message_rows(&fx.pool).await;
    assert_eq!(rows.len(), 4, "旧行×2 + 本轮 user/assistant: {rows:#?}");
    assert_eq!(rows[0].id, "old-u");
    assert_eq!(rows[1].id, "old-a");

    // 本轮事件从 seq=1 正常写入（该会话首个事件纪元，append-only 语义不受旧行影响）
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "assistant_message",
            "turn_ended",
            "context_breakdown",
        ]
    );
    assert_event_invariants(&events, &fx.user_msg_id);
}

// =========================================================================
// 场景 8：降级链换档（B2-S4）—— Quota 即时换 / 限流耗尽换 / 链尽终态 / 无链回归锁
//
// 生产 resolver（Stronghold 取 key + create_provider 重建适配器）在这里换成
// 内存 MapResolver：profile id → 备用 MockProvider。主 provider 同样由用例
// 组装（FailNTimesThenNormal 扮演挂掉的主模型 / RateLimited 扮演限流中），
// 对两份 Arc<MockProvider> 克隆共享调用计数——「谁产出、谁没被再调」即换档
// 是否发生的最硬证据。
// =========================================================================

/// 内存降级链 resolver（e2e 注入件）：profile id → (别名, 备用 provider)。
/// 未命中 = NotFound（生产侧 profile 已删的同构形态——try_switch_model 按跳档处理）。
struct MapResolver {
    entries: std::collections::HashMap<String, (String, Arc<MockProvider>)>,
}

#[async_trait]
impl FallbackResolver for MapResolver {
    async fn resolve(
        &self,
        profile_id: &str,
        agent_max_tokens: i32,
        _cache_prompt: bool,
    ) -> AppResult<ResolvedModel> {
        let (alias, provider) =
            self.entries
                .get(profile_id)
                .cloned()
                .ok_or_else(|| AppError::NotFound {
                    resource: "model_profile",
                    id: profile_id.to_string(),
                })?;
        let model = provider.model.clone();
        // 档位视觉判定与生产 resolver 同一入口；e2e 的 agent 不开显式开关（0），
        // 完全由 mock 的模型名查内置表——换档回归锁靠它让主/降级档判定不同
        let eff_vision =
            crate::harness::capabilities::effective_vision(0, "mock", &model, Some(profile_id));
        Ok(ResolvedModel {
            profile_id: profile_id.to_string(),
            alias,
            provider,
            api_key: "fb-key".into(),
            model: model.clone(),
            max_tokens: effective_output_cap(agent_max_tokens, "mock", &model, Some(profile_id)),
            eff_vision,
        })
    }
}

/// 种子一行 model_profiles（五必列即可——sort/created/updated 有默认值，
/// 健康三列可空：record_error/record_ok 是 UPDATE，行在即落、无行静默）。
async fn seed_profile(pool: &SqlitePool, id: &str) {
    sqlx::query(
        "INSERT INTO model_profiles (id, alias, provider, model, api_key_ref)
         VALUES (?, ?, 'glm', ?, ?)",
    )
    .bind(id)
    .bind(format!("别名-{id}"))
    .bind(format!("model-{id}"))
    .bind(format!("profile:{id}"))
    .execute(pool)
    .await
    .expect("seed model_profile");
}

/// 读 profile 健康状态 slug（None = 行不存在；Some(None) 不会出现——行在即记）。
async fn profile_health(pool: &SqlitePool, id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT last_health FROM model_profiles WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("query profile health")
}

/// 用例 A：Quota 族（智谱 1113 → GlmResourcePack）确定性失败——不可重试分支
/// **即时**拦截换档（零退避、零错误终态），备用档接手产出终稿。
#[tokio::test]
async fn quota_first_attempt_switches_and_completes() {
    let pool = seeded_pool("{}").await;
    seed_profile(&pool, "mp-main").await;
    seed_profile(&pool, "mp-b").await;

    let main = Arc::new(MockProvider::new(
        "glm-main",
        MockScenario::FailNTimesThenNormal {
            // 智谱 1113 措辞 → GlmResourcePack（Quota 族、不可重试）；
            // times 给大保证主模型本回合永不自愈——回合成功即换档实证
            error_message:
                "HTTP 429: {\"code\":1113,\"message\":\"余额不足或无可用资源包\"}（mock）".into(),
            times: 5,
        },
    ));
    // 备用档：times=0 的 FailNTimesThenNormal = 纯计数正常流（NormalReply 场景
    // 不递增 call_index——MockProvider 只有三个计数场景，断言 call_count 用此形态）
    let backup = Arc::new(MockProvider::new(
        "glm-backup",
        MockScenario::FailNTimesThenNormal {
            error_message: "不可达（备用档 times=0）".into(),
            times: 0,
        },
    ));
    let mut entries = std::collections::HashMap::new();
    entries.insert("mp-b".to_string(), ("备用档".to_string(), backup.clone()));

    let mut fx = run_turn_core(
        pool,
        main.clone(),
        std::collections::HashMap::new(),
        FallbackPlan::new(
            vec!["mp-b".into()],
            Arc::new(MapResolver { entries }),
            Some("mp-main".into()),
            1024,
            false,
        ),
    )
    .await;
    let summary = finish(&mut fx).await;

    // 换档后回合正常完成（备用档 NormalReply 终稿）
    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(summary.final_text, "Hello from MockProvider");
    assert_eq!(main.call_count(), 1, "Quota 即时换档：主模型失败一次即换");
    assert_eq!(backup.call_count(), 1, "备用档接手恰一次调用");

    // 事件序：model_switch 独立 kind（决策 9），落在 turn_context 与 assistant_message 之间
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "model_switch",
            "assistant_message",
            "turn_ended",
            "context_breakdown",
        ],
        "换档回合的事件 kind 序"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
    let sw: crate::harness::event_log::ModelSwitchPayload =
        serde_json::from_str(&events[2].payload).expect("model_switch payload");
    assert_eq!(sw.from_profile_id.as_deref(), Some("mp-main"));
    assert_eq!(sw.to_profile_id, "mp-b");
    assert_eq!(sw.to_alias, "备用档");
    assert_eq!(sw.to_model, "glm-backup");
    assert_eq!(sw.reason, "quota");
    assert_eq!(sw.attempt, 1);
    // from_model 不断言：e2e 无 model_override → 换出档位模型名为空串（生产路径
    // 来自 ctx.model 快照，此处仅保证字段存在不 panic）

    // UI：换档 toast 事件在；全程零 chat:error / chat:retrying（零退避）
    let names = fx.emitter.names();
    assert!(
        names.contains(&"chat:model-switched".to_string()),
        "应含换档 toast 事件: {names:?}"
    );
    assert!(
        !names.contains(&"chat:error".to_string()),
        "换档成功不应有错误终态: {names:?}"
    );
    assert!(
        !names.contains(&"chat:retrying".to_string()),
        "Quota 族不退避白等: {names:?}"
    );

    // 健康记录：主档 quota（record_error 先于链游走）、备用档 ok（Ok 返回处 record_ok）
    assert_eq!(
        profile_health(&fx.pool, "mp-main").await.as_deref(),
        Some("quota")
    );
    assert_eq!(
        profile_health(&fx.pool, "mp-b").await.as_deref(),
        Some("ok")
    );
}

/// 用例 E：主档回探（2026-11-04）——quota 即时换档后，冷却期满的下一轮先用
/// 主档试一次；主档已恢复即切回（reason=recovered），整回合零错误终态。
/// 生产实案：GLM Coding 端点瞬态 1113 把整个长回合钉死在降档（DeepSeek 烧穿）。
#[tokio::test]
async fn probe_returns_to_primary_after_cooldown() {
    let pool = seeded_pool("{}").await;
    seed_profile(&pool, "mp-main").await;
    seed_profile(&pool, "mp-b").await;

    // 主档：第 1 次 quota 失败（1113 措辞 → GlmResourcePack）→ 第 2 次（回探）正常文本
    let main = Arc::new(MockProvider::new(
        "glm-main",
        MockScenario::FailNTimesThenNormal {
            error_message:
                "HTTP 429: {\"code\":1113,\"message\":\"余额不足或无可用资源包\"}（mock）".into(),
            times: 1,
        },
    ));
    // 备用档：第 1 次（换档接手轮）产出 tool_use 撑出第二轮；第 2 次文本不会到达
    let backup = Arc::new(MockProvider::new(
        "glm-backup",
        MockScenario::ToolCallThenText {
            tool_name: "echo".into(),
            arguments: r#"{"msg":"hi"}"#.into(),
        },
    ));
    let mut entries = std::collections::HashMap::new();
    entries.insert("mp-b".to_string(), ("备用档".to_string(), backup.clone()));
    // 主档也要进 resolver：回探经 resolver resolve 主档（生产同构——ProfileFallbackResolver
    // 对任意 profile id 可解析；漏了就是 NotFound 顺延冷却，回探不发生）
    entries.insert("mp-main".to_string(), ("主档".to_string(), main.clone()));
    let mut map = std::collections::HashMap::new();
    map.insert("echo".to_string(), Arc::new(EchoTool) as Arc<dyn McpClient>);

    let mut fx = run_turn_core(
        pool,
        main.clone(),
        map,
        FallbackPlan::new(
            vec!["mp-b".into()],
            Arc::new(MapResolver { entries }),
            Some("mp-main".into()),
            1024,
            false,
        )
        .with_probe_cooldown(Duration::from_secs(0)),
    )
    .await;
    let summary = finish(&mut fx).await;

    // 回合成功收尾，终稿来自主档（FailNTimesThenNormal 第 2 次的正常文本）
    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(summary.final_text, "Hello from MockProvider");
    assert_eq!(summary.rounds, 2, "备用档工具轮 + 主档回探收尾轮");
    // 主档被调两次：轮 0 quota 失败 + 轮 1 回探成功
    assert_eq!(main.call_count(), 2, "回探真的回了主档");
    // 备用档被调一次：轮 0 换档接手产出 tool_use（之后不再被调 = 已切回）
    assert_eq!(backup.call_count(), 1, "切回后备用档不再接手");

    // 事件序：两条 model_switch（quota 换出 + recovered 切回）
    let events = event_rows(&fx.pool).await;
    let switches: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "model_switch")
        .collect();
    assert_eq!(switches.len(), 2, "换出 + 切回两事件: {:#?}", kinds(&events));
    let sw2: crate::harness::event_log::ModelSwitchPayload =
        serde_json::from_str(&switches[1].payload).expect("recovered payload");
    assert_eq!(sw2.reason, "recovered");
    assert_eq!(sw2.from_profile_id.as_deref(), Some("mp-b"));
    assert_eq!(sw2.to_profile_id, "mp-main");
    assert_eq!(sw2.to_model, "glm-main");
    assert_event_invariants(&events, &fx.user_msg_id);

    // 消息行 model 列诚实化（finalize 回写）：轮 0 行（备用档产出）= glm-backup；
    // 轮 1 终答行（主档产出）= glm-main
    let rows = message_rows(&fx.pool).await;
    let asst_rows: Vec<_> = rows.iter().filter(|r| r.role == "assistant").collect();
    assert_eq!(asst_rows.len(), 2, "两轮 assistant 行");
    assert_eq!(
        asst_rows[0].model.as_deref(),
        Some("glm-backup"),
        "换档轮的行写实际生成模型（出生主档值被 finalize 回写纠正）"
    );
    assert_eq!(asst_rows[1].model.as_deref(), Some("glm-main"));
}

/// 用例 B：限流退避耗尽后换档（拦截点③）——4 次尝试（MAX_ATTEMPTS=4）+
/// 1+2+4=7s 退避后链接手；期间 chat:retrying 逐次可见（真等 7s smoke，
/// finish 30s 护栏内）。
#[tokio::test]
async fn rate_limited_exhausts_then_switches() {
    let pool = seeded_pool("{}").await;
    seed_profile(&pool, "mp-main").await;
    seed_profile(&pool, "mp-b").await;

    // 主模型：429 文案的计数形态（RateLimited 场景同样不递增 call_index，
    // 见用例 A 注释）；times 给大保证退避期间永不自愈——换档实证才干净
    let main = Arc::new(MockProvider::new(
        "glm-main",
        MockScenario::FailNTimesThenNormal {
            error_message: "HTTP 429: rate limit exceeded (mock)".into(),
            times: 5,
        },
    ));
    // 备用档用计数形态（同上）
    let backup = Arc::new(MockProvider::new(
        "glm-backup",
        MockScenario::FailNTimesThenNormal {
            error_message: "不可达（备用档 times=0）".into(),
            times: 0,
        },
    ));
    let mut entries = std::collections::HashMap::new();
    entries.insert("mp-b".to_string(), ("备用档".to_string(), backup.clone()));

    let mut fx = run_turn_core(
        pool,
        main.clone(),
        std::collections::HashMap::new(),
        FallbackPlan::new(
            vec!["mp-b".into()],
            Arc::new(MapResolver { entries }),
            Some("mp-main".into()),
            1024,
            false,
        ),
    )
    .await;
    let summary = finish(&mut fx).await;

    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(summary.final_text, "Hello from MockProvider");
    assert_eq!(
        main.call_count(),
        4,
        "退避重试打满 MAX_ATTEMPTS=4 后才轮到链（先自愈后换档）"
    );
    assert_eq!(backup.call_count(), 1);

    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "model_switch",
            "assistant_message",
            "turn_ended",
            "context_breakdown",
        ],
        "限流耗尽换档的事件 kind 序（与用例 A 同形）"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
    let sw: crate::harness::event_log::ModelSwitchPayload =
        serde_json::from_str(&events[2].payload).expect("model_switch payload");
    assert_eq!(sw.reason, "rate_limited");
    assert_eq!(sw.to_profile_id, "mp-b");
    assert_eq!(sw.attempt, 1);

    // 退避期间 chat:retrying 逐次可见（3 次：等待 1s/2s/4s 各一次）
    let names = fx.emitter.names();
    let retrying = names
        .iter()
        .filter(|n| n.as_str() == "chat:retrying")
        .count();
    assert_eq!(retrying, 3, "3 次退避各 emit 一次: {names:?}");
    assert!(
        names.contains(&"chat:model-switched".to_string()),
        "应含换档 toast 事件: {names:?}"
    );
    assert!(
        !names.contains(&"chat:error".to_string()),
        "换档成功不应有错误终态: {names:?}"
    );

    // 健康记录：主档限流 + 备用档成功
    assert_eq!(
        profile_health(&fx.pool, "mp-main").await.as_deref(),
        Some("rate_limited")
    );
    assert_eq!(
        profile_health(&fx.pool, "mp-b").await.as_deref(),
        Some("ok")
    );
}

/// 用例 C：链尽终态——chain 指向不存在的 profile（MapResolver 未命中 = 生产侧
/// profile 已删的同构形态），跳档后链尽走原终态：message_error + abort 收尾。
#[tokio::test]
async fn chain_exhausted_fails_round() {
    let pool = seeded_pool("{}").await;
    seed_profile(&pool, "mp-main").await;
    // mp-ghost 刻意不进 MapResolver——resolve NotFound → 跳档 → 链尽

    let main = Arc::new(MockProvider::new(
        "glm-main",
        MockScenario::FailNTimesThenNormal {
            error_message:
                "HTTP 429: {\"code\":1113,\"message\":\"余额不足或无可用资源包\"}（mock）".into(),
            times: 5,
        },
    ));
    let mut fx = run_turn_core(
        pool,
        main.clone(),
        std::collections::HashMap::new(),
        FallbackPlan::new(
            vec!["mp-ghost".into()],
            Arc::new(MapResolver {
                entries: std::collections::HashMap::new(),
            }),
            Some("mp-main".into()),
            1024,
            false,
        ),
    )
    .await;
    let summary = finish(&mut fx).await;

    assert_eq!(summary.finish_reason, "abort");
    assert_eq!(main.call_count(), 1, "Quota 即时拦截（链尽不再退避重试）");

    // 事件序：链尽不落 model_switch（换档不发生），走 message_error 终态——
    // 与「换档路径不落 message_error」互为镜像
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "message_error",
            "turn_ended"
        ],
        "链尽终态的事件 kind 序"
    );
    assert_event_invariants(&events, &fx.user_msg_id);
    let ended: crate::harness::event_log::TurnEndedPayload =
        serde_json::from_str(&events[3].payload).expect("turn_ended payload");
    assert_eq!(ended.termination, "abort");

    // UI：chat:error 终态在、无换档 toast
    let names = fx.emitter.names();
    assert!(
        names.contains(&"chat:error".to_string()),
        "链尽应有错误终态: {names:?}"
    );
    assert!(
        !names.contains(&"chat:model-switched".to_string()),
        "链尽不 emit 换档事件: {names:?}"
    );

    // 健康记录：record_error 先于链游走——链尽也留主档失败痕
    assert_eq!(
        profile_health(&fx.pool, "mp-main").await.as_deref(),
        Some("quota")
    );
}

/// 用例 D：无链回归锁——empty() FallbackPlan（resolver None）下不可重试失败的
/// 终态与 legacy 逐字节一致（三拦截点全部 no-op）。
#[tokio::test]
async fn no_fallback_keeps_legacy_behavior() {
    let pool = seeded_pool("{}").await;

    let main = Arc::new(MockProvider::new(
        "glm-main",
        MockScenario::FailNTimesThenNormal {
            error_message:
                "HTTP 429: {\"code\":1113,\"message\":\"余额不足或无可用资源包\"}（mock）".into(),
            times: 5,
        },
    ));
    let mut fx = run_turn_core(
        pool,
        main.clone(),
        std::collections::HashMap::new(),
        FallbackPlan::empty(),
    )
    .await;
    let summary = finish(&mut fx).await;

    assert_eq!(summary.finish_reason, "abort");
    assert_eq!(main.call_count(), 1);

    // 与用例 C 同形（无链 = 零跳档零换档的链尽）；不 seed 任何 profile——
    // record_error 对 active=None 是 no-op，无行可记也不报错
    let events = event_rows(&fx.pool).await;
    assert_eq!(
        kinds(&events),
        vec![
            "user_message",
            "turn_context",
            "message_error",
            "turn_ended"
        ],
        "无链 legacy 终态的事件 kind 序"
    );
    assert_event_invariants(&events, &fx.user_msg_id);

    let names = fx.emitter.names();
    assert!(names.contains(&"chat:error".to_string()));
    assert!(!names.contains(&"chat:model-switched".to_string()));
    assert!(!names.contains(&"chat:retrying".to_string()));
}


// =========================================================================
// 工具返图落库/LLM 分家（a291676 + e5b1770 回归锁，2026-10-26）
// =========================================================================

/// 返图工具（view_image/show_image 形态）：execute_with_output 带一个 1×1 PNG。
struct PngTool;

#[async_trait]
impl McpClient for PngTool {
    fn name(&self) -> &str {
        "show_image"
    }
    fn description(&self) -> &str {
        "e2e 返图工具"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]})
    }
    fn authorization_level(&self) -> crate::harness::mcp::types::AuthorizationLevel {
        crate::harness::mcp::types::AuthorizationLevel::Always
    }
    async fn execute(&self, _args: &str) -> AppResult<String> {
        Err(crate::error::AppError::Internal("须走 execute_with_output".into()))
    }
    async fn execute_with_output(
        &self,
        _args: &str,
        _ctx: &crate::harness::mcp::client::ToolContext,
    ) -> AppResult<crate::harness::mcp::client::ToolOutput> {
        // 1×1 红 PNG
        let img = image::RgbImage::from_pixel(1, 1, image::Rgb([200, 40, 40]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .expect("encode png");
        Ok(crate::harness::mcp::client::ToolOutput::with_image(
            "{\"path\":\"e2e.png\"}",
            buf,
        ))
    }
}

/// 把 agent-1 的视觉能力显式改档（分家测试要确定性——seed 默认值随模型表漂移）。
async fn set_agent_vision(pool: &SqlitePool, on: i64) {
    sqlx::query("UPDATE agents SET supports_vision = ? WHERE id = 'agent-1'")
        .bind(on)
        .execute(pool)
        .await
        .expect("set vision");
}

fn count_images(blocks: &[ContentBlock]) -> usize {
    blocks.iter().filter(|b| matches!(b, ContentBlock::Image { .. })).count()
}

/// Image 块 data 值级断言（批次 Z/A3）：PNG base64 魔数前缀（\x89PNG → "iVBOR"）。
/// 只数块形状的 count 断言放不过空 data（外置指针形态 / 序列化丢字段）——事件侧
/// 1467 行已是值级，DB/LLM 两侧对齐同强度。
fn expect_png_b64(data: &str, ctx: &str) {
    let head: String = data.chars().take(12).collect();
    assert!(
        !data.is_empty() && data.starts_with("iVBOR"),
        "{ctx}：Image data 须为非空 PNG base64，实际前 12 字符 = {head:?}"
    );
}

/// 首个 Image 块的 data（值级断言取值用）。
fn first_image_data(blocks: &[ContentBlock]) -> Option<String> {
    blocks.iter().find_map(|b| match b {
        ContentBlock::Image { data, .. } => Some(data.clone()),
        _ => None,
    })
}

/// **非视觉 agent**（分家核心断言）：返图工具执行后——
/// 1. DB 的 tool_result 行 blocks 含 Image（落库 = 前端展示数据源）；
/// 2. 下轮 LLM 请求不含任何 Image（绝不向非视觉模型塞图；代读文本在 content）；
/// 3. chat:tool-result 事件携带 images（live 展示数据源）。
#[tokio::test]
async fn non_vision_agent_tool_image_persisted_but_stripped_from_llm() {
    let pool = seeded_pool("{}").await;
    set_agent_vision(&pool, 0).await;
    let mut map = std::collections::HashMap::new();
    map.insert("show_image".to_string(), Arc::new(PngTool) as Arc<dyn McpClient>);
    let mut fx = run_turn_core(
        pool,
        Arc::new(MockProvider::new(
            "mock-model",
            MockScenario::ToolCallThenText {
                tool_name: "show_image".into(),
                arguments: r#"{"path":"e2e.png"}"#.into(),
            },
        )),
        map,
        FallbackPlan::empty(),
    )
    .await;
    let summary = finish(&mut fx).await;
    assert_eq!(summary.finish_reason, "stop", "工具轮 + 收尾轮应正常完成");

    // 1) 落库：user tool_result 行 blocks 含 Image
    let rows = message_rows(&fx.pool).await;
    let tool_row = rows
        .iter()
        .find(|r| r.role == "user" && r.content_blocks.contains("tool_result"))
        .expect("tool_result 行");
    let blocks: Vec<ContentBlock> = serde_json::from_str(&tool_row.content_blocks).expect("blocks json");
    assert_eq!(count_images(&blocks), 1, "Image 块必须落库（前端展示数据源）");
    expect_png_b64(&first_image_data(&blocks).unwrap_or_default(), "落库 tool_result 行");

    // 2) LLM 侧：所有请求的消息不含 Image（第二次请求含 tool_result 轮）
    for (i, msgs) in fx.mock.received_messages().iter().enumerate() {
        for m in msgs {
            let n = count_images(&m.content);
            assert_eq!(
                n, 0,
                "第 {i} 次请求的 {:?} 消息含 {n} 个 Image——非视觉 LLM 请求不得含图（阶段 G 剥离失效）",
                m.role
            );
        }
    }
    assert!(fx.mock.received_messages().len() >= 2, "工具轮后应有第二次请求");

    // 3) live 事件：chat:tool-result 携带 images
    let events = fx.emitter.events.lock().expect("emitter").clone();
    let tr = events
        .iter()
        .find(|(n, _)| n == "chat:tool-result")
        .expect("tool-result 事件");
    let imgs = tr.1["images"].as_array().expect("images 字段");
    assert!(!imgs.is_empty(), "事件须携带图（live 展示数据源）");
    assert!(imgs[0]["data"].as_str().is_some_and(|d| !d.is_empty()));
}

/// **视觉 agent**：Image 落库 + 下轮 LLM 请求保留 Image（模型直读）。
#[tokio::test]
async fn vision_agent_tool_image_persisted_and_passed_to_llm() {
    let pool = seeded_pool("{}").await;
    set_agent_vision(&pool, 1).await;
    let mut map = std::collections::HashMap::new();
    map.insert("show_image".to_string(), Arc::new(PngTool) as Arc<dyn McpClient>);
    let mut fx = run_turn_core(
        pool,
        Arc::new(MockProvider::new(
            "mock-model",
            MockScenario::ToolCallThenText {
                tool_name: "show_image".into(),
                arguments: r#"{"path":"e2e.png"}"#.into(),
            },
        )),
        map,
        FallbackPlan::empty(),
    )
    .await;
    let summary = finish(&mut fx).await;
    assert_eq!(summary.finish_reason, "stop");

    // 落库含 Image
    let rows = message_rows(&fx.pool).await;
    let tool_row = rows
        .iter()
        .find(|r| r.role == "user" && r.content_blocks.contains("tool_result"))
        .expect("tool_result 行");
    let blocks: Vec<ContentBlock> = serde_json::from_str(&tool_row.content_blocks).expect("blocks json");
    assert_eq!(count_images(&blocks), 1);
    expect_png_b64(&first_image_data(&blocks).unwrap_or_default(), "落库 tool_result 行（视觉）");

    // 第二次请求（工具轮之后）的 user 消息含 Image——视觉模型直读
    let received = fx.mock.received_messages();
    assert!(received.len() >= 2, "工具轮后应有第二次请求");
    let second = &received[1];
    let mut tool_msgs = 0usize;
    let mut llm_img: Option<String> = None;
    for m in second.iter().filter(|m| m.role == "user") {
        for b in &m.content {
            if let ContentBlock::Image { data, .. } = b {
                tool_msgs += 1;
                llm_img = Some(data.clone());
            }
        }
    }
    assert_eq!(tool_msgs, 1, "视觉 agent 的下轮请求应保留 1 个 Image 供模型直读");
    expect_png_b64(&llm_img.unwrap_or_default(), "下轮 LLM 请求的 Image");
}

// =========================================================================
// 换档后的视觉能力（2026-12-18 缺陷修复回归锁）
//
// 缺陷：有效视觉能力每回合按主模型算一次后不再变——降级链换到无视觉档位后，
// 阶段 G 的剥离与门② 的注入仍按主模型判断，图片照样发给无视觉模型（请求被拒，
// 且这类错误不触发换档，回合直接报错）。
// 修后不变式：视觉能力随**当前实际档位**走；无视觉档位的请求里绝不出现 Image 块。
// =========================================================================

/// 让 agent-1 的主模型成为「表内视觉模型」且不靠显式开关——判定完全由模型表
/// 驱动，这样换到表外的纯文本档位后，按档位重算才会得到不同的结果。
async fn set_main_model_to_table_vision(pool: &SqlitePool) {
    sqlx::query(
        "UPDATE agents SET model = 'glm-5.3-flash', supports_vision = 0 WHERE id = 'agent-1'",
    )
    .execute(pool)
    .await
    .expect("set table-vision main model");
}

/// 夹具前提：两个模型名在模型表里的视觉判定必须一有一无（表会演进——前提失效时
/// 在这里报清楚，而不是让下游断言变成无法解释的失败）。
fn assert_fixture_models_differ_in_vision() {
    use crate::harness::capabilities::effective_vision as vision;
    assert!(
        vision(0, "anthropic", "glm-5.3-flash", None),
        "夹具前提：主档模型名须命中内置表的视觉档"
    );
    assert!(
        !vision(0, "mock", "deepseek-v4-pro", None),
        "夹具前提：降级档模型名须不命中内置表的视觉档"
    );
}

/// 1×1 红 PNG 的 base64（用户发图用；PngTool 同款字节）。
fn tiny_png_b64() -> String {
    let img = image::RgbImage::from_pixel(1, 1, image::Rgb([200, 40, 40]));
    let mut buf = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .expect("encode png");
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, buf)
}

/// 断言一次 LLM 请求里没有任何 Image 块；返回其中全部文本（Text 块 +
/// ToolResult 正文）拼接，供调用方继续断言文案。
fn assert_no_images(label: &str, msgs: &[crate::infra::protocol::ChatMessage]) -> String {
    let mut text = String::new();
    for m in msgs {
        let n = count_images(&m.content);
        assert_eq!(
            n, 0,
            "{label}：{:?} 消息含 {n} 个 Image——无视觉档位不得收到图片",
            m.role
        );
        for b in &m.content {
            match b {
                ContentBlock::Text { text: t } => {
                    text.push_str(t);
                    text.push('\n');
                }
                ContentBlock::ToolResult { content, .. } => {
                    text.push_str(content);
                    text.push('\n');
                }
                _ => {}
            }
        }
    }
    text
}

/// 本回合用户消息，与 `chat_cmd::send_message` 的拼装同构。返回 `(LLM 视图块,
/// 落库块)`：视觉 agent 的 LLM 视图带事1 元提示；落库块在插入元提示**之前**克隆
/// （发送侧同序）——适配只许改发给模型的视图，不许污染落库内容。
fn user_blocks_with_image() -> (Vec<ContentBlock>, Vec<ContentBlock>) {
    let persist = vec![
        ContentBlock::image(tiny_png_b64(), "image/png"),
        ContentBlock::text("这张图是什么颜色"),
    ];
    let hint = crate::harness::attachments::build_modality_hint(&persist)
        .expect("有图应返回元提示块");
    let mut llm = persist.clone();
    llm.insert(0, hint);
    (llm, persist)
}

/// 工具返图：视觉主档 quota 即时换档到无视觉档位后——
/// 1. 无视觉档位的每一次请求都不含 Image（修前：门② 仍注入原图、阶段 G 仍保留）；
/// 2. 工具结果按无视觉路径处理（诚实说明写进 content，模型语义不丢）；
/// 3. 落库行与 live 事件仍带图（给用户看的图不依赖模型的视觉能力）。
#[tokio::test]
async fn fallback_to_non_vision_tier_never_receives_tool_images() {
    assert_fixture_models_differ_in_vision();
    let pool = seeded_pool("{}").await;
    set_main_model_to_table_vision(&pool).await;
    seed_profile(&pool, "mp-main").await;
    seed_profile(&pool, "mp-b").await;

    let main = Arc::new(MockProvider::new(
        "glm-5.3-flash",
        MockScenario::FailNTimesThenNormal {
            error_message:
                "HTTP 429: {\"code\":1113,\"message\":\"余额不足或无可用资源包\"}（mock）".into(),
            times: 5,
        },
    ));
    // 降级档：先调返图工具，再收尾
    let backup = Arc::new(MockProvider::new(
        "deepseek-v4-pro",
        MockScenario::ToolCallThenText {
            tool_name: "show_image".into(),
            arguments: r#"{"path":"e2e.png"}"#.into(),
        },
    ));
    let mut entries = std::collections::HashMap::new();
    entries.insert("mp-b".to_string(), ("纯文本档".to_string(), backup.clone()));
    let mut map = std::collections::HashMap::new();
    map.insert("show_image".to_string(), Arc::new(PngTool) as Arc<dyn McpClient>);

    let mut fx = run_turn_core(
        pool,
        main.clone(),
        map,
        FallbackPlan::new(
            vec!["mp-b".into()],
            Arc::new(MapResolver { entries }),
            Some("mp-main".into()),
            1024,
            false,
        ),
    )
    .await;
    let summary = finish(&mut fx).await;
    assert_eq!(summary.finish_reason, "stop", "换档后回合应正常完成");
    assert_eq!(main.call_count(), 1, "Quota 即时换档：主档失败一次即换");

    let backup_calls = backup.received_messages();
    assert_eq!(backup_calls.len(), 2, "无视觉档位：工具轮 + 收尾轮");
    for (i, msgs) in backup_calls.iter().enumerate() {
        assert_no_images(&format!("无视觉档位第 {i} 次请求"), msgs);
    }
    // 门② 走的是无视觉路径：工具结果 content 带诚实说明（e2e 未配置视觉读取 →
    // 无凭据代读）。修前这里是「原图直塞」——content 只有工具自己的 JSON。
    let second = assert_no_images("无视觉档位第 1 次请求", &backup_calls[1]);
    assert!(
        second.contains("当前模型无视觉能力"),
        "工具结果应说明图片按无视觉方式处理，实际: {second}"
    );

    // 落库行仍含 Image（前端展示数据源）
    let rows = message_rows(&fx.pool).await;
    let tool_row = rows
        .iter()
        .find(|r| r.role == "user" && r.content_blocks.contains("tool_result"))
        .expect("tool_result 行");
    let blocks: Vec<ContentBlock> =
        serde_json::from_str(&tool_row.content_blocks).expect("blocks json");
    assert_eq!(count_images(&blocks), 1, "Image 块必须落库");
    expect_png_b64(&first_image_data(&blocks).unwrap_or_default(), "落库 tool_result 行（换档后）");

    // live 事件仍带图 + 门② 的代读/剥离入日志
    let ui = fx.emitter.events.lock().expect("emitter").clone();
    let tr = ui
        .iter()
        .find(|(n, _)| n == "chat:tool-result")
        .expect("tool-result 事件");
    assert!(
        tr.1["images"].as_array().is_some_and(|a| !a.is_empty()),
        "事件须携带图"
    );
    let events = event_rows(&fx.pool).await;
    assert_event_invariants(&events, &fx.user_msg_id);
    assert!(
        events.iter().any(|e| e.kind == "modal_adapted"
            && e.payload.contains("\"stage\":\"tool_image\"")),
        "门② 的无视觉适配应入日志: {:?}",
        kinds(&events)
    );
}

/// 用户发图：视觉主档首次请求即 quota 失败 → 换到无视觉档位——无视觉档位收到的是
/// 文字（代读结果或诚实说明），不是原图；视觉元提示（「你已直接收到 N 张图」）也不
/// 随视图下发（它与「图片已省略」自相矛盾）。
#[tokio::test]
async fn fallback_to_non_vision_tier_adapts_user_images() {
    assert_fixture_models_differ_in_vision();
    let pool = seeded_pool("{}").await;
    set_main_model_to_table_vision(&pool).await;
    seed_profile(&pool, "mp-main").await;
    seed_profile(&pool, "mp-b").await;

    let main = Arc::new(MockProvider::new(
        "glm-5.3-flash",
        MockScenario::FailNTimesThenNormal {
            error_message:
                "HTTP 429: {\"code\":1113,\"message\":\"余额不足或无可用资源包\"}（mock）".into(),
            times: 5,
        },
    ));
    let backup = Arc::new(MockProvider::new(
        "deepseek-v4-pro",
        MockScenario::FailNTimesThenNormal {
            error_message: "不可达（降级档 times=0）".into(),
            times: 0,
        },
    ));
    let mut entries = std::collections::HashMap::new();
    entries.insert("mp-b".to_string(), ("纯文本档".to_string(), backup.clone()));

    let (llm_blocks, persist_blocks) = user_blocks_with_image();
    let mut fx = run_turn_with_blocks(
        pool,
        main.clone(),
        std::collections::HashMap::new(),
        FallbackPlan::new(
            vec!["mp-b".into()],
            Arc::new(MapResolver { entries }),
            Some("mp-main".into()),
            1024,
            false,
        ),
        llm_blocks,
        persist_blocks,
    )
    .await;
    let summary = finish(&mut fx).await;
    assert_eq!(summary.finish_reason, "stop", "换档后回合应正常完成");

    // 视觉主档那一次：收到原图
    let main_calls = main.received_messages();
    assert_eq!(main_calls.len(), 1);
    let main_user = main_calls[0].last().expect("本回合用户消息");
    assert_eq!(count_images(&main_user.content), 1, "视觉主档应收到原图");

    // 无视觉档位那一次：没有原图，有诚实说明，没有视觉元提示
    let backup_calls = backup.received_messages();
    assert_eq!(backup_calls.len(), 1);
    let text = assert_no_images("无视觉档位请求", &backup_calls[0]);
    assert!(text.contains("这张图是什么颜色"), "用户正文保留: {text}");
    assert!(
        text.contains("当前模型不支持视觉"),
        "应说明图片无法识别及原因（e2e 未配置视觉读取）: {text}"
    );
    assert!(
        !text.contains("你已通过视觉通道直接收到"),
        "视觉元提示不得下发给无视觉档位: {text}"
    );

    // 适配只改 LLM 视图：落库的用户消息仍是原图
    let rows = message_rows(&fx.pool).await;
    let user_row = rows.iter().find(|r| r.role == "user").expect("user 行");
    assert_eq!(count_images(&blocks_of(user_row)), 1, "落库内容不被适配视图污染");

    // 模型真实消费的内容入日志（Model-visible means logged）
    let events = event_rows(&fx.pool).await;
    assert_event_invariants(&events, &fx.user_msg_id);
    let adapted: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "modal_adapted")
        .collect();
    assert_eq!(adapted.len(), 1, "换档时的用户图片适配恰一条: {:?}", kinds(&events));
    assert!(
        adapted[0].payload.contains("\"stage\":\"fallback_switch\""),
        "payload: {}",
        adapted[0].payload
    );
}

/// 回探切回：无视觉档位期间缓冲区里的原图不被破坏——冷却期满回探主档（视觉）
/// 成功后，主档再次收到原始图片；无视觉档位那一次请求里没有原图。
#[tokio::test]
async fn probe_back_to_vision_primary_restores_raw_user_images() {
    assert_fixture_models_differ_in_vision();
    let pool = seeded_pool("{}").await;
    set_main_model_to_table_vision(&pool).await;
    seed_profile(&pool, "mp-main").await;
    seed_profile(&pool, "mp-b").await;

    // 主档：第 1 次 quota 失败 → 第 2 次（回探）正常
    let main = Arc::new(MockProvider::new(
        "glm-5.3-flash",
        MockScenario::FailNTimesThenNormal {
            error_message:
                "HTTP 429: {\"code\":1113,\"message\":\"余额不足或无可用资源包\"}（mock）".into(),
            times: 1,
        },
    ));
    // 降级档：产出一次工具调用撑出第二轮（回探发生在轮顶）
    let backup = Arc::new(MockProvider::new(
        "deepseek-v4-pro",
        MockScenario::ToolCallThenText {
            tool_name: "echo".into(),
            arguments: r#"{"msg":"hi"}"#.into(),
        },
    ));
    let mut entries = std::collections::HashMap::new();
    entries.insert("mp-b".to_string(), ("纯文本档".to_string(), backup.clone()));
    entries.insert("mp-main".to_string(), ("主档".to_string(), main.clone()));
    let mut map = std::collections::HashMap::new();
    map.insert("echo".to_string(), Arc::new(EchoTool) as Arc<dyn McpClient>);

    let (llm_blocks, persist_blocks) = user_blocks_with_image();
    let mut fx = run_turn_with_blocks(
        pool,
        main.clone(),
        map,
        FallbackPlan::new(
            vec!["mp-b".into()],
            Arc::new(MapResolver { entries }),
            Some("mp-main".into()),
            1024,
            false,
        )
        .with_probe_cooldown(Duration::from_secs(0)),
        llm_blocks,
        persist_blocks,
    )
    .await;
    let summary = finish(&mut fx).await;
    assert_eq!(summary.finish_reason, "stop");
    assert_eq!(main.call_count(), 2, "主档：quota 失败一次 + 回探一次");
    assert_eq!(backup.call_count(), 1, "降级档只在换出期间被调一次");

    // 无视觉档位：没有原图，有诚实说明
    let backup_calls = backup.received_messages();
    let text = assert_no_images("无视觉档位请求", &backup_calls[0]);
    assert!(text.contains("当前模型不支持视觉"), "应说明图片无法识别: {text}");
    assert!(
        !text.contains("你已通过视觉通道直接收到"),
        "视觉元提示不得下发给无视觉档位: {text}"
    );

    // 切回视觉主档：原图与元提示原样回来
    let main_calls = main.received_messages();
    let restored = assert_eq_images(1, "回探后主档请求", &main_calls[1]);
    assert!(
        restored.contains("你已通过视觉通道直接收到"),
        "切回视觉档位后元提示应恢复: {restored}"
    );
    assert!(
        !restored.contains("当前模型不支持视觉"),
        "切回视觉档位后不应残留无视觉说明: {restored}"
    );

    // 换出 + 切回两事件；用户图片适配只做一次（缓存复用，不重复代读）
    let events = event_rows(&fx.pool).await;
    assert_event_invariants(&events, &fx.user_msg_id);
    let switches: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "model_switch")
        .collect();
    assert_eq!(switches.len(), 2, "换出 + 切回: {:?}", kinds(&events));
    let adapted = events
        .iter()
        .filter(|e| e.kind == "modal_adapted")
        .count();
    assert_eq!(adapted, 1, "用户图片适配恰一次: {:?}", kinds(&events));
}

/// 断言一次 LLM 请求里 Image 块的数量恰为 `want`；返回其中全部文本拼接。
fn assert_eq_images(
    want: usize,
    label: &str,
    msgs: &[crate::infra::protocol::ChatMessage],
) -> String {
    let mut text = String::new();
    let mut images = 0usize;
    for m in msgs {
        for b in &m.content {
            match b {
                ContentBlock::Image { .. } => images += 1,
                ContentBlock::Text { text: t } => {
                    text.push_str(t);
                    text.push('\n');
                }
                ContentBlock::ToolResult { content, .. } => {
                    text.push_str(content);
                    text.push('\n');
                }
                _ => {}
            }
        }
    }
    assert_eq!(images, want, "{label}：Image 块数量");
    text
}
