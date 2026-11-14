// IcePaw 前端业务类型定义 — 仅保留当前使用的类型

// ============================================================================
// Agent
// ============================================================================

/** agent.yaml 读取/解析失败；message 为后端脱敏原因与修复建议。 */
export interface AgentConfigIssue {
  kind: "read" | "parse";
  path: string;
  line: number | null;
  column: number | null;
  message: string;
}

export interface Agent {
  id: string;
  name: string;
  provider: string;
  model: string;
  system_prompt: string;
  base_url: string | null;
  temperature: number;
  max_tokens: number;
  extra_params: Record<string, unknown>;
  sort_order: number;
  cache_prompt: boolean;
  max_history_messages?: number | null;
  context_window?: number | null;
  enabled_tools?: string[] | null;
  /** 工具集范围（组选择三态：group:组键 / server:配置id / 裸工具名；null/空 = 全部，默认全开）。
   *  写入走 set_agent_tool_scopes（旋钮唯一通道）；AgentForm「工具」区块是工具面唯一编辑
   *  权威（旧白名单保存时并入并摘除）；与 enabled_tools 串联（交集）保留为手写 yaml
   *  双设的防御语义 */
  tool_scopes?: string[] | null;
  supports_vision?: boolean;
  description?: string;
  avatar?: string | null;
  /** 默认执行目录；项目会话可由项目工作区覆盖，不决定 Agent 配置位置。 */
  workspace_path?: string | null;
  /** 后端生成的固定配置目录（只读），agent.yaml 位于此目录。 */
  config_dir?: string | null;
  /** 引用的模型配置 id（null = 手动模式，provider/model 等四字段即权威） */
  model_profile_id?: string | null;
  /** 降级链 profile id（null = 无链；后端批 2 消费） */
  fallback_profile_ids?: string[] | null;
  config_from_file?: boolean;
  /** null/缺省表示无配置错误；与合法无文件 legacy 状态区分。 */
  config_issue?: AgentConfigIssue | null;
  /** 生命周期标记（migration 61）：standard=用户常规 / router=项目调度中枢 /
   *  ephemeral=临时 worker。列表/选择器消费一律走 agent store 的 visibleAgents；
   *  undefined 兼容视为 standard（后端旧负载）。 */
  agent_kind?: string;
  created_at: string;
  updated_at: string;
  has_api_key: boolean;
}

/** agent.yaml 字段快照（get_agent_yaml_fields 返回；null = 未设置/默认自适应） */
export interface AgentYamlFields {
  max_total_tokens: number | null;
  tool_max_rounds: number | null;
  system_prompt: string | null;
}

export interface NewAgent {
  id: string;
  name: string;
  provider: string;
  model: string;
  api_key: string;
  base_url?: string;
  system_prompt?: string;
  temperature?: number;
  max_tokens?: number;
  extra_params?: string;
  cache_prompt?: boolean;
  max_history_messages?: number | null;
  context_window?: number | null;
  enabled_tools?: string[] | null;
  supports_vision?: boolean;
  workspace_path?: string;
  avatar?: string;
  /** 引用的模型配置 id（引用模式跳过 provider/model/api_key 必填） */
  model_profile_id?: string;
  fallback_profile_ids?: string[];
}

export interface AgentUpdate {
  id: string;
  name?: string;
  provider?: string;
  model?: string;
  system_prompt?: string;
  base_url?: string;
  temperature?: number;
  max_tokens?: number;
  extra_params?: string;
  cache_prompt?: boolean;
  max_history_messages?: number | null;
  context_window?: number | null;
  enabled_tools?: string[] | null;
  supports_vision?: boolean;
  workspace_path?: string | null;
  /** 头像：undefined=不改 / null=清空 / string=设定（双层 Option 语义） */
  avatar?: string | null;
  /** 模型引用：undefined=不改 / null=解除引用回手动 / string=设引用 */
  model_profile_id?: string | null;
  /** 降级链：undefined=不改 / null=清链 / 数组=设链 */
  fallback_profile_ids?: string[] | null;
}

// ============================================================================
// Provider（模型提供方目录——后端 PROVIDERS 注册表经 list_providers 下发，
// 前端唯一数据源，勿在组件内再硬编码 provider 列表）
// ============================================================================

/** 协议族：决定鉴权 header 与端点拼接规则 */
export type ProviderProtocolKind = "openai" | "anthropic";

export interface ProviderInfo {
  /** 注册名（存库值，如 "glm-coding"） */
  name: string;
  protocol: ProviderProtocolKind;
  /** 默认地址；custom 为空串（必须显式填 base_url） */
  default_url: string;
  /** 备选探测端点 [标签, 地址]——未显式填地址时按 [默认, ...备选] 顺序回退探测 */
  alt_urls: [string, string][];
  /** 展示名（下拉主行） */
  label: string;
  /** 补充说明（下拉副行） */
  note: string | null;
  /** 是否必须配 API Key（ollama/custom 为 false） */
  requires_key: boolean;
  /** 是否必须显式填写 API URL（仅 custom） */
  requires_base_url: boolean;
  /** API Key 申请页地址（免 key 厂商为 null）——表单「去申请」直达 */
  key_url: string | null;
  /** OpenAI 兼容端点（视觉代读 / embedding 用；与 default_url 刻意分列——
   *  MiniMax 聊天走 /anthropic、视觉/嵌入走 /v1。null = 该厂商不提供） */
  openai_url: string | null;
  /** 隐藏条目：不进前端下拉（旧入口/已下线），存量 agent 编辑仍可解析 */
  hidden: boolean;
  /** 静态模型目录（起点参考；「拉取」拿实时列表，手输永远保留） */
  models: string[];
}

/** test_provider_connection 结果：探测失败不是命令失败（ok=false + error 行内展示） */
export interface ProviderConnectionResult {
  ok: boolean;
  model_count: number;
  models: string[];
  error: string | null;
  /** 实际走通的端点地址（多端点回退时可能是备选端点）——回填 API URL 固化下来 */
  matched_url: string | null;
}

/** test_agent_model_chain 结果：模拟 agent 发送路径（主模型起按序仿真换档）。
 *  ok=true 时 profile_id/alias/model = 命中档位（非首档即降级命中）；ok=false =
 *  全链不可用，error 为最后失败原文（三段式） */
export interface ModelChainTestResult {
  ok: boolean;
  profile_id: string | null;
  alias: string | null;
  model: string | null;
  error: string | null;
}

// ============================================================================
// Conversation
// ============================================================================

export interface Conversation {
  id: string;
  agent_id: string;
  title: string;
  pinned: boolean;
  created_at: string;
  updated_at: string;
  toolsOverride?: Record<string, boolean> | null;
  project_id?: string | null;
  /** 会话类型（MA-1，后端 migration 45；旧数据后端已兜底 'chat'）：
   *  'chat'=用户↔agent · 'delegation'=agent 委派子会话（侧栏隐藏，经委派卡片/项目任务列表进入） */
  kind?: string;
  /** 委派子会话的父会话 id（kind='delegation' 时必有；后端深度=1 护栏保证父为 chat 会话） */
  parent_conversation_id?: string | null;
  /** 收件政策（MA-3，migration 52；2026-09-10 默认 accept）：'accept'=自动消费（默认）·
   *  'hold'=扣住待批准（回投免扣）· 'refuse'=拒收 */
  inbox_policy?: string;
  /** 频道 v1 归档时刻（migration 54；NULL = 活会话。频道归档 = 原项目删除的
   *  软删除：记录只读保留，散落 scope 侧栏可见「已归档」） */
  archived_at?: string | null;
  auto_approve?: boolean;
  /** 旧版本读取兼容字段；当前频道统一由 Router 调度，不作为 UI 模式开关。 */
  router_mode?: boolean;
}

export interface NewConversation {
  agent_id: string;
  title?: string;
  project_id?: string | null;
}

// ============================================================================
// 频道 v1（kind='channel' 会话的项目频道视图，commands/channel_cmd.rs 镜像）
// ============================================================================

/** 频道成员档案（@ 弹层候选 / 头部成员清单共用；= project_agents 现读投影） */
export interface ChannelMemberInfo {
  agent_id: string;
  name: string;
  /** 'coordinator' | 'lead' | 'member' */
  role: string;
}

/** 频道视图：频道行（可能已归档）+ 成员；旧治理字段仅供读取兼容。 */
export interface ChannelView {
  channel: Conversation | null;
  members: ChannelMemberInfo[];
  /** 旧版统筹位，当前 UI 不据此展示执行职责。 */
  coordinator_agent_id: string | null;
  /** 旧版指定状态，当前 UI 不提供任命/罢免。 */
  coordinator_appointed: boolean;
  /** 旧版本读取兼容字段，当前频道不再有模式切换。 */
  router_mode: boolean;
}

// ============================================================================
// Project（项目维度）
// ============================================================================

/** 项目成员（project_agents 关联表） */
export interface ProjectAgent {
  project_id: string;
  agent_id: string;
  role: string;
  joined_at: string;
}

/**
 * 项目。后端 `Project` 用 `#[serde(flatten)]` 把 ProjectRow 字段展开到顶层，
 * 再附带 `agents`，故此处字段全部平铺。
 */
export interface Project {
  id: string;
  name: string;
  description: string;
  icon: string;
  sort_order: number;
  workspace_path?: string | null;
  theme_color?: string | null;
  /** 项目头像图片（base64 dataURL；null 走名字渐变兜底） */
  avatar?: string | null;
  archived: boolean;
  created_at: string;
  updated_at: string;
  agents?: ProjectAgent[];
  router_model_profile_id?: string | null;
}

export interface ProjectRouterConfig {
  project_profile_id: string | null;
  global_profile_id: string | null;
  effective_profile_id: string | null;
  source: "project" | "global" | "member" | "none";
}

/** 创建项目入参（含初始成员 agent_ids，role 默认 member） */
export interface NewProject {
  name: string;
  description?: string;
  icon?: string;
  workspace_path?: string;
  theme_color?: string;
  avatar?: string;
  agent_ids?: string[];
}

/** 更新项目入参（partial update；undefined = 不改 / null = 清空） */
export interface UpdateProject {
  id: string;
  name?: string;
  description?: string;
  icon?: string;
  workspace_path?: string | null;
  theme_color?: string | null;
  avatar?: string | null;
}

/** 项目上下文读取结果（get_project_context）。
 *  available=false = 未解析到默认工作区（防御分支，正常启动不触发——
 *  preferences 会自动初始化默认工作区）；两文件内容读失败降级空串。 */
export interface ProjectContext {
  available: boolean;
  dir?: string | null;
  project_md: string;
  conventions_md: string;
}

// ============================================================================
// MA-2 项目台账 / 项目轨迹 / 概览（纯只读派生：任务 ≡ kind='delegation' 会话）
// ============================================================================

/** 任务台账行（list_project_tasks）。终态推导见 utils/taskStatus.ts：
 *  running 由前端流式 overlay（streamingConvIds），done/failed 由 termination 分桶。 */
export interface ProjectTask {
  conv_id: string;
  title: string;
  /** 执行者（被委派的专家 agent；名字 agent store 解析，无 FK 语义） */
  executor_agent_id: string;
  /** 发起者（null ≡ 用户发起） */
  initiator_agent_id: string | null;
  /** 委派图边——父会话（跳转回父会话用） */
  parent_conversation_id: string | null;
  started_at: string;
  updated_at: string;
  /** 最后一条 turn_ended 落库时间（无 = 进行中/中断） */
  ended_at: string | null;
  termination: string | null;
  rounds: number | null;
  /** 任务级成本（批 P2-3）：全部 turn_ended 计费口径 Σ；null = 无 usage 数据 */
  billed_tokens?: number | null;
}

/** 项目事件流行（list_project_events）：`SessionEvent` 同构 + 会话标注列
 *  （后端 serde(flatten) 使 JSON 与单会话事件完全一致，只是多两列）。 */
export type ProjectEvent = SessionEvent & {
  session_title: string;
  session_kind: string; // chat | delegation
};

/** 项目概览统计（get_project_overview）。open（进行中+中断）不单列——
 *  前端由 tasks_total - 三桶推得。 */
export interface ProjectAgentShare {
  agent_id: string;
  messages: number;
  /** token 估算合计（messages.token_count SUM；展示标 ≈） */
  tokens: number;
}

export interface ProjectOverview {
  chat_conversations: number;
  delegation_conversations: number;
  messages: number;
  tasks_total: number;
  tasks_done: number;
  tasks_failed: number;
  tasks_ended_other: number;
  last_activity_at: string | null;
  /** 成员消息占比（「成员分布」横条排行；名字/模型前端 agent store 解析） */
  agent_shares: ProjectAgentShare[];
}

// ============================================================================
// Message
// ============================================================================

export type MessageRole = "user" | "assistant" | "system";

export interface Message {
  id: string;
  conversation_id: string;
  role: MessageRole;
  content: string;
  content_blocks: string;
  token_count: number | null;
  error: string | null;
  created_at: string;
  rowid: number;
  model: string | null;
  /** MA-3 来件来源元数据（消费回合物化的 user 消息才有；后端 JSON 字符串，
   *  坏数据后端已降级 null）。incoming 卡的权威数据源——有它就不走文本解析。 */
  incoming_source?: IncomingSourceMeta | null;
  /** 频道 v1 发送者 agent id（行级权威，migration 54；NULL = 用户消息或 1v1
   *  隐含会话 agent）。频道页按它做行级头像与分组 sender 维度。 */
  sender_agent_id?: string | null;
  /** 发送者名字快照（列表读路径由 assistant_message 事件派生 enrichment；
   *  归档频道回看时 agent 可能已删，名字快照是兜底）。 */
  sender_agent_name?: string | null;
  /** 本轮生成耗时毫秒（stream 开始 → finalize，非整回合时长；同上派生）。
   *  完成时间 = created_at + 此值——「生成中发出」判定与组级时间区间用。 */
  turn_duration_ms?: number | null;
  /** 统计事实（非表列，Layer B：list_messages_by_turns 读时算好随页返回）。
   *  组级聚合（工具计数/思考段数门槛）的省解析快路径——有它直接求和，
   *  无它（旧命令行 / live 流式行）回落前端本地 JSON 解析。仅 assistant 行有。 */
  stats?: MessageFacts | null;
}

/** 消息统计事实（Layer B，后端 compute_page_facts 产）。口径镜像 ChatMessages.vue
 *  的组级聚合（groupToolStats/groupThinkingStats），豁免判定（结构化卡片不计入）
 *  在后端窄化冻结、两侧同 fixture 测试锁漂移。 */
export interface MessageFacts {
  /** 通用工具行数（结构化卡豁免后） */
  tool_uses: number;
  /** 其中配对 tool_result is_error=true 的行数（未配对不计错） */
  tool_errors: number;
  /** 思考段数 */
  think_segs: number;
}

/** MA-3 来件来源（与后端 event_log::IncomingSourceMeta 字段镜像） */
export interface IncomingSourceMeta {
  source_conversation_id: string;
  source_conversation_title: string;
  source_agent_name: string;
}

/** 回合制分页返回形状（list_messages_by_turns）：rows 时间正序 + 服务端权威
 *  has_more + 下页游标（本页最旧纳入回合的锚 rowid；has_more=false 时缺席）。
 *  游标必须原样回传，勿从前端 messages[0] 自造——乐观行 rowid:0 不是锚。 */
export interface MessageTurnPage {
  rows: Message[];
  has_more: boolean;
  next_before_anchor_rowid?: number | null;
}

// ============================================================================
// 流式聊天事件 payload
// ============================================================================

export interface ChatStartPayload {
  conversation_id: string;
  user_message_id: string;
  assistant_message_id: string;
  /** 含附件时：后端 materialize 后的 content_blocks（含提取正文），用于 patch 乐观用户消息 */
  user_content_blocks?: string | null;
}

/** 多轮工具调用中，每轮工具后创建下一轮 assistant 占位时 emit */
export interface ChatAssistantStartPayload {
  conversation_id: string;
  message_id: string;
  /** 本轮实际模型（换档后 ≠ 主模型；缺席回落 currentModel——旧后端兼容） */
  model?: string | null;
}

/** 委派子会话创建成功即 emit（运行中卡片/任务胶囊可达；前端据此刷新会话列表） */
export interface DelegationStartedPayload {
  /** 父会话 id */
  conversation_id: string;
  child_conversation_id: string;
  agent_name: string;
  title: string;
  /** 触发委派的 tool_use id（按卡绑定子会话的精确键；旧后端为 null） */
  tool_use_id?: string | null;
}

export interface ChatChunkPayload {
  conversation_id: string;
  message_id: string;
  delta: string;
}

export interface ChatDonePayload {
  conversation_id: string;
  message_id: string;
  finish_reason: string;
  usage?: { prompt_tokens: number; completion_tokens: number; cached_tokens: number };
  /** 本 turn 完成的 LLM 轮数（与 turn_ended 事件的 rounds 同源同值）。
   *  finish_reason=tool_use 提示行按此分叉文案；旧后端缺席 → undefined 回落通用文案 */
  rounds?: number;
}


/** send_message 重处理阶段心跳（后端 Pipeline / OCR / 写库期间 emit）。
 *  前端订阅 chat:processing 仅做 resetSendTimeout()——撑住 60s 静默
 *  超时窗口，避免多图串行 OCR 触发误判 sending=false。 */
export interface ChatProcessingPayload {
  conversation_id: string;
  /** 阶段词表：pipeline | ocr | db_write */
  stage: string;
  message: string;
  progress?: [number, number]; // [done, total]，仅 OCR 阶段填
}

export interface ChatErrorPayload {
  conversation_id: string;
  message_id: string;
  kind: string;
  message: string;
}

export interface ChatRetryingPayload {
  conversation_id: string;
  message_id: string;
  attempt: number;
  max_attempts: number;
  reason?: string;
}

export interface ChatRoundStatePayload {
  conversation_id: string;
  round: number;
  elapsed_ms: number;
  tokens_prompt: number;
  tokens_completion: number;
  cached_tokens: number;
  retry_count: number;
}

export type ContentBlock =
  | { type: "text"; text: string }
  | { type: "image"; data: string; media_type: string }
  | { type: "tool_use"; id: string; name: string; input: string }
  | { type: "tool_result"; tool_use_id: string; content: string; is_error?: boolean }
  | { type: "thinking"; thinking: string; signature?: string; duration_ms?: number }
  | { type: "attachment"; name: string; kind: string; size: number }
  /** @ 引用卡（纯 UI；LLM 读后端 materialize 展开的 text 块） */
  | { type: "reference"; ref_kind: "conversation" | "agent" | "message"; target_id: string; display: string };

/**
 * 聊天文件附件（office/pdf）。后端在 send_message 入口 materialize：
 * 每个附件产出 `attachment`（UI 卡片元信息，不发给 LLM）+ `text`（提取正文，发 LLM）。
 * 与后端 `AttachedFile` 对齐。
 */
export interface AttachedFile {
  /** 文件名（含扩展名），决定后端解析格式 */
  name: string;
  /** base64 编码字节（不含 data URL 前缀） */
  data: string;
}

// ============================================================================
// session-events / 会话轨迹回放（与后端 harness::event_log 对齐）
// list_session_events 命令返回；event 按 kind 判别，payload 类型随之窄化。
// 详见 docs/backend-api-reference.md 与 harness/event_log.rs
// ============================================================================

/** 单条会话事件（list_session_events 返回元素；payload 已在服务端 parse） */
export interface SessionEventBase {
  id: number;
  session_id: string;
  seq: number; // seq 正序 = 权威回放序
  actor: string; // "user" 或 "agent:<agent_id>"
  turn_id: string | null;
  message_id: string | null;
  created_at: string;
}
export type SessionEvent =
  | (SessionEventBase & { kind: "turn_context"; payload: TurnContextPayload })
  | (SessionEventBase & { kind: "user_message"; payload: UserMessagePayload })
  | (SessionEventBase & { kind: "assistant_message"; payload: AssistantMessagePayload })
  | (SessionEventBase & { kind: "tool_execution"; payload: ToolExecutionPayload })
  | (SessionEventBase & { kind: "tool_result_message"; payload: ToolResultMessagePayload })
  | (SessionEventBase & { kind: "attachment_stored"; payload: AttachmentStoredPayload })
  | (SessionEventBase & { kind: "summary_created"; payload: SummaryPayload })
  | (SessionEventBase & { kind: "summary_updated"; payload: SummaryPayload })
  | (SessionEventBase & { kind: "message_error"; payload: MessageErrorPayload })
  | (SessionEventBase & { kind: "message_discarded"; payload: MessageDiscardedPayload })
  | (SessionEventBase & { kind: "turn_ended"; payload: TurnEndedPayload })
  | (SessionEventBase & { kind: "modal_adapted"; payload: ModalAdaptedPayload })
  | (SessionEventBase & { kind: "hook_injected"; payload: HookInjectedPayload })
  | (SessionEventBase & { kind: "plan_updated"; payload: PlanUpdatedPayload })
  | (SessionEventBase & { kind: "model_switch"; payload: ModelSwitchPayload })
  | (SessionEventBase & { kind: "cross_session_message"; payload: CrossSessionMessagePayload })
  | (SessionEventBase & { kind: "cross_session_message_settled"; payload: CrossSessionMessageSettledPayload })
  | (SessionEventBase & { kind: "channel_election"; payload: ChannelElectionPayload })
  | (SessionEventBase & { kind: "channel_coordinator"; payload: ChannelCoordinatorPayload })
  | (SessionEventBase & { kind: "channel_router_migrated"; payload: ChannelRouterMigratedPayload })
  | (SessionEventBase & { kind: "channel_mention"; payload: ChannelMentionPayload })
  | (SessionEventBase & { kind: "router_decision"; payload: RouterDecisionPayload })
  | (SessionEventBase & { kind: "router_attachment_access"; payload: RouterAttachmentAccessPayload })
  | (SessionEventBase & { kind: "router_request_submitted"; payload: RouterRequestSubmittedPayload })
  | (SessionEventBase & { kind: "router_model_call"; payload: RouterModelCallPayload })
  | (SessionEventBase & { kind: "worker_spawned"; payload: WorkerSpawnedPayload })
  | (SessionEventBase & { kind: "worker_lifecycle"; payload: WorkerLifecyclePayload })
  | (SessionEventBase & { kind: "context_breakdown"; payload: ContextBreakdownPayload });

/** Router 决策按 decision_id 追加阶段；planned 不代表任务已启动。 */
export interface RouterDecisionPayload {
  v: 1;
  decision_id: string;
  phase: "planned" | "dispatched" | "failed" | "completed" | "blocked" | "cancelled";
  action: "gate" | "assign" | "spawn" | "redirect" | "error" | "complete" | "continue" | "blocked" | "workflow";
  trigger: { kind: "message" | "delegation" | "review" | "followup"; reference_id: string };
  source_conversation_id: string;
  router_agent_id: string | null;
  router_conversation_id: string | null;
  candidates: Array<{ agent_id: string; name: string }>;
  targets: Array<{ agent_id: string; child_conversation_id: string }>;
  reason: string;
  usage: TokenUsage | null;
  started_at?: string;
  duration_ms?: number;
  model_profile_id?: string;
  model?: string;
  model_attempts?: Array<{ started_at: string; duration_ms: number; model_profile_id: string | null;
    model: string; status: string; usage: TokenUsage | null }>;
  validated_plan?: unknown;
}

export interface RouterModelCallPayload {
  v: 1;
  call_id: string;
  decision_id: string;
  phase: "started" | "finished";
  model_profile_id: string | null;
  provider: string;
  model: string;
  max_tokens: number;
  temperature: number;
  started_at: string;
  duration_ms: number | null;
  messages: unknown[];
  output: string | null;
  status: "running" | "succeeded" | "cancelled" | "failed";
  usage: TokenUsage | null;
  error: string | null;
}

export interface ChatRouterStatePayload { conversation_id: string; active: boolean }
export interface ChatRouterReportPayload { conversation_id: string; message_id: string }
export interface ChatRouterFailedPayload { conversation_id: string; message: string }

/** 子任务获准读取父频道来源附件；仅授权事实，不代表已读取或工具执行成功。 */
export interface RouterAttachmentAccessPayload {
  v: 1;
  parent_conversation_id: string;
  source_message_ids: string[];
  initial_message_id: string;
}

export interface RouterRequestSubmittedPayload {
  v: 1;
  origin_conversation_id: string;
  origin_agent_id: string;
  origin_turn_id: string;
  origin_tool_use_id: string;
  channel_conversation_id: string;
  channel_message_id: string;
}

// ============================================================================
// MA-3 跨会话通讯（与后端 harness::event_log 两 payload / commands::inbox_cmd 对齐）
// ============================================================================

/** `cross_session_message` 投递事实——pending 来件（有投递无同 message_id 的
 *  settled 即 pending；标题/agent 名是投递时刻快照，源会话改名不追溯） */
export interface CrossSessionMessagePayload {
  v?: number;
  message_id: string;
  source_conversation_id: string;
  source_conversation_title: string;
  source_agent_id: string;
  source_agent_name: string;
  content: string;
  expect_reply: boolean;
  delivered_at_unix: number;
}

/** `cross_session_message_settled` 终态——consumed（消费回合已发起）/ refused（拒绝） */
export interface CrossSessionMessageSettledPayload {
  v?: number;
  message_id: string;
  action: "consumed" | "refused";
  /** auto（投递即时/回合结束排空）· user-approval（收件箱批准）· user-refused（收件箱拒绝） */
  by: string;
}

/** 收件箱单条 pending 投影（list_inbox 返回元素） */
export interface InboxItem {
  message_id: string;
  source_conversation_id: string;
  source_conversation_title: string;
  source_agent_id: string;
  source_agent_name: string;
  content: string;
  expect_reply: boolean;
  /** 来件为 expect_reply 的回投（回投在 hold 政策下也免扣自动消费；pill 展示差异） */
  is_reply?: boolean;
  delivered_at_unix: number;
}

/** 收件箱视图（list_inbox 返回）：pending 列表（投递序）+ 当前收件政策 */
export interface InboxView {
  policy: string;
  items: InboxItem[];
}

// ============================================================================
// 频道 v1（与后端 harness::event_log 三 payload 镜像；行为事实事件，
// 不物化系统消息行——前端通知条据此渲染）
// ============================================================================

/** `channel_mention`——一跳路由事实（正常发生与护栏拦截两态）。turn_id 恒
 *  `chain:{链头消息id}`（三侧同归组键）；from 缺省 = 用户消息触发。 */
export interface ChannelMentionPayload {
  v?: number;
  /** 发起方（null = 用户消息触发——真 @ 点名或广播接令，由 broadcast 分野；有值 = 成员接力 from） */
  from_agent_id?: string | null;
  to_agent_id: string;
  /** 广播接令（true = 无 @ 的用户消息由统筹者接令；false/缺席 = 真 @ 点名
   *  或成员接力——from_agent_id 为 null 的两义由此分野，旧事件缺席按点名） */
  broadcast?: boolean;
  /** 本链第几跳（1 起；拦截态无意义置 0） */
  hop_index: number;
  /** 本跳之后队列剩余跳数 */
  chain_remaining: number;
  /** 护栏拦截原因（null = 正常发生）：
   *  pair_repeat（乒乓互 @）· chain_limit（链达上限）· frequency（频率闸）·
   *  user_preempted（用户插话取消）· ambiguous_name（重名歧义）·
   *  coordinator_failed（指定档统筹故障降级） */
  blocked_reason?: string | null;
}

/** `worker_spawned`——临时工作者出生档案（Router 化批 P1-4；落 worker 会话流） */
export interface WorkerSpawnedPayload {
  v?: number;
  worker_agent_id: string;
  creator_agent_id: string;
  /** 父会话（身份头「查看父会话」数据源） */
  parent_conversation_id: string;
  purpose: string;
  model_profile_id: string;
  tool_scopes: string[];
  max_total_tokens?: number | null;
  /** readonly（只读自动放行）/ card（宽面经用户批准） */
  approval: string;
}

/** `worker_lifecycle`——临时工作者终态（ready 必附验收性产出摘要） */
export interface WorkerLifecyclePayload {
  v?: number;
  worker_agent_id: string;
  /** ready（正常完成）/ failed（异常/熔断/取消）/ expired（超龄退役，P1-5） */
  state: string;
  finish_reason: string;
  acceptance?: string | null;
  billed_tokens?: number | null;
}

/** worker 会话身份档（get_worker_profile 命令返回；身份条渲染位，批 P1-5） */
export interface WorkerProfile {
  worker_agent_id: string;
  worker_name: string;
  /** 行生命周期：ephemeral（活跃）/ standard（已转正）/ expired（已退役） */
  agent_kind: string;
  spawned?: WorkerSpawnedPayload | null;
  lifecycle?: WorkerLifecyclePayload | null;
}

/** `channel_election`——选举事实（一届 = started → N×vote → result 三相） */
export interface ChannelElectionVote {
  voter_agent_id: string;
  /** null = 弃权（reason 说明） */
  candidate_agent_id?: string | null;
  reason?: string | null;
}

export interface ChannelElectionTallyItem {
  agent_id: string;
  votes: number;
}

export interface ChannelElectionResult {
  tally: ChannelElectionTallyItem[];
  /** null = 全员弃权（胜者空缺，广播降级态） */
  winner_agent_id?: string | null;
  /** 平票裁决方式（"joined_at" = 最早加入者胜出） */
  tie_break?: string | null;
}

export interface ChannelElectionPayload {
  v?: number;
  phase: "started" | "vote" | "result";
  vote?: ChannelElectionVote | null;
  result?: ChannelElectionResult | null;
}

/** `channel_coordinator`——统筹位变更事实：
 *  appointed / removed = 用户手势（C5 指定档）· elected / failed-over = 系统动作 */
export interface ChannelCoordinatorPayload {
  v?: number;
  action: "elected" | "appointed" | "removed" | "failed-over";
  agent_id?: string | null;
  reason?: string | null;
}

/** 频道升级事实；历史保留但不自动重放，不代表历史任务已完成。 */
export interface ChannelRouterMigratedPayload {
  v: number;
  from_mode: "legacy";
  to_mode: "router";
  migration_version: number;
  project_id: string | null;
  last_user_rowid: number;
  history_policy: "preserve_without_replay";
}

export interface TurnContextPayload {
  v?: number;
  provider: string;
  effective_model: string;
  model_override?: string | null;
  tools_enabled: boolean;
  tool_names: string[];
  temperature?: number | null;
  max_tokens?: number | null;
  tool_max_rounds?: number | null;
  budget_max_tokens?: number | null;
  context_window?: number | null;
}
// ============================================================================
// 上下文开销可观测化（③，与后端 harness::event_log ContextBreakdown* 对齐）
// ============================================================================

/** `context_breakdown` 段级组成：label 词表见后端 context::anatomy
 *  （system_persona/system_tool_hint/system_os_context/system_delegation_hint/
 *   system_word_style/tool_defs/summary/history/user_message/user_images） */
export interface ContextBreakdownSegment {
  label: string;
  /** 本地估算 token（CJK 1/字、其余约 4 字符/token；工具 JSON 偏低估） */
  est: number;
  /** 可选计数（工具数/历史消息数/图片数） */
  count?: number;
}

/** 请求体稳定指纹三元组（12 hex FNV）——跨回合缓存 miss 归因的比对基线 */
export interface ContextBreakdownFingerprint {
  tools: string;
  /** system 稳定段（persona+tool_hint+delegation+word_style，不含 os） */
  system_stable: string;
  /** os_context 稳定核（时间行冻结后——工作目录/时区/project.md 变才变） */
  os_stable: string;
}

/** 逐轮请求序列（每个 LLM 请求一条） */
export interface ContextBreakdownRound {
  /** 本轮请求 prompt_tokens 真值（provider 回传 usage） */
  prompt: number;
  /** 其中缓存命中部分（0 = 全 miss） */
  cached: number;
  /** 本轮实际发送的工具列表指纹 */
  tools_hash: string;
  /** 本轮请求前是否有注入（BeforeLlm 钩子 / 预算提醒） */
  injected: boolean;
  /** 本轮是否发生过降级链换档（缓存命名空间切换） */
  model_switched: boolean;
  /** 本轮实际使用的模型名（换档诚实化 2026-11-04；旧事件缺席） */
  model?: string;
  /** 本轮 completion_tokens（旧事件缺席按 0） */
  completion?: number;
}

/** `context_breakdown`——一条事件装整回合的上下文组成 + 指纹 + 逐轮 usage 序列 */
export interface ContextBreakdownPayload {
  v?: number;
  segments: ContextBreakdownSegment[];
  /** 各段估算之和 */
  est_total: number;
  /** provider 回传的回合首轮 prompt 真值（缺 = 无 usage 的回合） */
  actual_prompt_tokens?: number;
  fingerprint: ContextBreakdownFingerprint;
  rounds: ContextBreakdownRound[];
}
/** `chat:budget` 事件 payload — 会话级 token 预算状态（HUD）。
 *  纯软护栏（2026-10-30）：预算触顶不再续期不再硬停，故无续期字段。 */
export interface ChatBudgetPayload {
  conversation_id: string;
  /** 本轮 usage 累计后的计费口径 Σ(未命中全价 + 命中 1/10 + 输出全价) */
  cumulative_tokens: number;
  /** 累计缓存命中 Σ cached_i（「缓存命中 X%」分子；规范语义含命中部分） */
  cumulative_cached_tokens: number;
  /** 累计总输入 Σ prompt_i（命中率分母；含命中部分，规范语义） */
  cumulative_prompt_tokens: number;
  /** 当前生效上限（= 初始上限，纯软护栏下不再自动抬升） */
  effective_cap: number;
  /** 初始上限（= turn_context.budget_max_tokens） */
  initial_cap: number;
  /** 当前工具轮数（0 起） */
  round: number;
  /** 本轮全 miss 的本地归因 slug 数组（③ 可观测化；词表见 utils/missHint，
   *  与后端 turn_cost::miss_slug 镜像。null = 本轮非全 miss / provider 未回 usage */
  miss_hint?: string[];
}
/** `chat:model-switched` 事件 payload — 降级换档 toast（瞬态 UI 事件，不入 session-event-log） */
export interface ChatModelSwitchedPayload {
  conversation_id: string;
  message_id: string;
  /** 换出档位模型名（legacy 手动主档无快照时为空串） */
  from_model: string;
  to_alias: string;
  to_model: string;
  /** 换档触发原因 slug（quota / rate_limited / network） */
  reason: string;
}
/** `model_switch` 事件 payload — 降级链换档记录（harness::event_log::ModelSwitchPayload） */
export interface ModelSwitchPayload {
  v?: number;
  from_profile_id?: string | null;
  from_model: string;
  to_profile_id: string;
  to_alias: string;
  to_model: string;
  /** 触发原因 slug（quota / rate_limited / network） */
  reason: string;
  /** 本回合第几次换档（1 起） */
  attempt: number;
  /** 触发换档的错误原文（截断；换档路径不落 message_error，这里留诊断线） */
  error?: string | null;
}
export interface UserMessagePayload { v?: number; content: string; blocks: ContentBlock[]; }
/** 频道发言者标注（C10 双轨事件侧；1v1 回合缺省 = 隐含会话 agent） */
export interface SenderMeta {
  agent_id: string;
  agent_name: string;
}
export interface AssistantMessagePayload {
  v?: number;
  model?: string | null;
  content: string;
  blocks: ContentBlock[];
  token_count?: number | null;
  duration_ms?: number | null; // 本轮生成耗时（毫秒；事件纪元早期无此字段）
  sender?: SenderMeta | null; // 频道成员回合才有（事件纪元 v1 起）
  round: number; // 0 起
  continuation: boolean; // 自动续写
}
export interface ToolExecutionPayload {
  v?: number;
  tool_call_id: string;
  tool_use_id?: string | null;
  tool_name: string;
  arguments: string; // JSON 字符串
  result?: string | null;
  is_error: boolean;
  duration_ms: number;
}
export interface ToolResultMessagePayload { v?: number; blocks: ContentBlock[]; }
export interface AttachmentPageItem { idx: number; name: string; kind: string; label: string; token_est: number; }
export interface AttachmentBytesItem { idx: number; name: string; ext: string; bytes_len: number; }
/** 后端 tag="kind" 判别枚举（rename snake_case） */
export type AttachmentStoredPayload =
  | { kind: "pages"; v?: number; items: AttachmentPageItem[] }
  | { kind: "bytes"; v?: number; items: AttachmentBytesItem[] };
export interface SummaryPayload {
  v?: number;
  summary_message_id: string;
  content: string;
  covered_until_rowid: number;
  /** 覆盖终点消息的首现事件 seq（Phase 2B 阶段 2 起主锚；旧事件无此字段 → undefined） */
  covered_until_seq?: number;
}
export interface MessageErrorPayload { v?: number; kind: string; error: string; }
export interface MessageDiscardedPayload { v?: number; reason: string; }
export interface TokenUsage { prompt_tokens: number; completion_tokens: number; cached_tokens: number; }
export interface TurnEndedPayload {
  v?: number;
  termination: string; // stop|length|max_tokens|tool_use|budget_exceeded|stuck|abort|error|interrupted(boot 自愈补记：进程死亡时 turn 中断)
  rounds: number;
  usage?: TokenUsage | null;
  user_token_count?: number | null;
}
export interface ModalAdaptedItem { index: number; outcome: string; ocr_text?: string | null; }
export interface ModalAdaptedPayload {
  v?: number;
  stage: string; // user_image|tool_image|history
  mode: string; // vision_passthrough|ocr_substitute|strip_to_marker
  items: ModalAdaptedItem[];
}
export interface HookInjectedPayload { v?: number; point: string; prompt: string; } // point: conversation_start|before_llm

/** 计划条目（plan_updated 事件与 get_session_plan 快照共用形状）。
 *  计划=意图文档（会话内容），与任务（委派会话，执行单元）正交——
 *  task_conversation_id 是「声明→执行」的引用边，勾选恒为 agent 判断。 */
export interface PlanItem {
  text: string;
  status: string; // pending | in_progress | done
  task_conversation_id?: string | null;
}

/** plan_updated 事件 payload（全量快照，回放 last-wins 取最后一条 = 当前计划） */
export interface PlanUpdatedPayload { v?: number; items: PlanItem[]; }

/** get_session_plan 命令返回（当前计划快照 + 落库时间） */
export interface PlanSnapshot { items: PlanItem[]; updated_at: string; }

/** list_turn_anchors 命令返回（UX #5 轮次导航条）：一轮 = 一条用户消息，
 *  轮号 = 下标 +1（与轨迹页「第 N 轮」同基准） */
export interface TurnAnchor { message_id: string; preview: string; created_at: string; }

export interface ChatToolCallStartPayload {
  conversation_id: string; message_id: string; id: string; name: string;
}
export interface ChatToolCallDeltaPayload {
  conversation_id: string; message_id: string; id: string; delta: string;
}
export interface ChatToolCallEndPayload {
  conversation_id: string; message_id: string; id: string;
}
export interface ChatToolResultPayload {
  conversation_id: string; message_id: string; tool_use_id: string; content: string; is_error: boolean;
  duration_ms: number;
  /** 工具回传图（2026-10-26 live 展示；缺席 = 无图） */
  images?: { data: string; media_type: string }[];
}
export interface ChatThinkingPayload {
  conversation_id: string; message_id: string; content: string;
}
export interface ChatSummaryInjectedPayload {
  conversation_id: string; summary_tokens: number; original_count: number; kept_count: number;
}
/** 摘要压缩进行中信号（0.9 阶段提示）：MemoryStage 发起摘要前 emit，
 *  气泡 footer「压缩历史消息中」的驱动；完成信号复用 summary-injected（仅成功路径）。 */
export interface ChatSummaryStartedPayload {
  conversation_id: string;
}

// ============================================================================
// 工具授权事件
// ============================================================================

export interface ToolAuthRequestPayload {
  request_id: string; tool_use_id: string; tool_name: string; file_path: string;
  arguments: string; conversation_id: string; message_id: string; reason: string;
  /** 参与路径及后端最终授权判定；旧负载缺省时仅展示 file_path。 */
  paths?: Array<{ key: string; path: string; resolved_path?: string; requires_approval: boolean }>;
  /** 此目录档实际记住的真实目录；null=无法确定，不提供目录授权，undefined兼容旧负载。 */
  directory_path?: string | null;
  /** 所属外部 server 展示名（2026-09-11 ③）：外部 server 工具带出——审批卡据此
   *  展示「此 Server（本会话）」第三档；内置工具缺省。*/
  server_name?: string | null;
}
/** 委派授权请求（chat:delegation-auth-request）：delegate_to_agent 建子会话前
 *  弹卡——目标 agent + 任务全文 + 预授权档。与工具授权共用 oneshot 应答通道
 *  （respond_tool_auth / ToolAuthResponse）。判别：payload 有 agent_name 字段。*/
export interface DelegationAuthRequestPayload {
  request_id: string; conversation_id: string; message_id: string;
  agent_name: string; agent_id: string; task: string;
}
/** #11 分层授权范围：once=仅本次（默认）/ this_dir=此目录含子目录（会话内）/
 *  this_tool=此工具（会话内，Confirm 级工具唯一扩围档）/ this_server=此 Server
 *  （会话内，该 server 全部工具免问，2026-09-11 ③）。与后端 AuthScope 对齐。*/
export type AuthScope = "once" | "this_dir" | "this_tool" | "this_server";
/** 委派预授权档（两档拍板 2026-09-03）：commands=命令免问（预授子会话
 *  run_command 工具档）；缺省/undefined = 逐次审批。与后端 DelegationGrant 对齐。*/
export type DelegationGrant = "commands";
export interface ToolAuthResponse {
  request_id: string; allowed: boolean; scope?: AuthScope;
  delegation_grant?: DelegationGrant;
}
/** store 侧待处理授权条目：payload + 前端收到时刻（120s 倒计时显示用）。
 *  payload 联合：工具授权 | 委派授权（判别用 "agent_name" in payload）。*/
export interface PendingAuthEntry {
  payload: ToolAuthRequestPayload | DelegationAuthRequestPayload;
  receivedAt: number;
}

// ============================================================================
// 用户选择请求（ask_user，2026-09-30：回合内人机决策点）
// ============================================================================

/** 选项条目 */
export interface AskUserOption {
  label: string;
  description?: string | null;
}
/** chat:ask-user-request 负载：agent 在需要用户拍板的分叉点发出，前端渲染
 *  选择卡（单选点击即答 / 多选勾选 + 提交），作答经 respond_ask_user 命令
 *  回后端，结果作为 tool_result 回到在途回合——回合不中断。常驻等待无超时，
 *  仅用户停止生成时后端发 chat:ask-user-request-cancel 清卡。 */
export interface AskUserRequestPayload {
  request_id: string;
  conversation_id: string;
  tool_use_id: string;
  question: string;
  options: AskUserOption[];
  multiple: boolean;
  allow_custom: boolean;
}
/** respond_ask_user 命令负载：answered（selected/custom_text 有效）|
 *  dismissed（用户跳过——agent 自行决策并说明）。 */
export interface AskUserResponse {
  request_id: string;
  action: "answered" | "dismissed";
  selected: string[];
  custom_text?: string | null;
}
/** store 侧待处理选择条目（与 PendingAuthEntry 同构；无倒计时——常驻等待） */
export interface PendingAskEntry {
  payload: AskUserRequestPayload;
  receivedAt: number;
}

// ============================================================================
// 屏幕共享通道（computer-use 批次④：授权与可见性的单位）
// ============================================================================

/** 附着会话（screen:channel-state 负载形态，键值拍平；与后端 AttachedConv 对齐） */
export interface ScreenChannelAttached {
  conv_id: string;
  agent_name: string;
  conv_title: string;
  purpose: string;
}

/** 通道单一全量事件负载（§4.9：形状跨步骤稳定）。步骤 1 只有 status/opened_at/
 *  attached 真生效；paused/hud_monitor/holder/queue/human_active/writing 随
 *  步骤 2-4 逐步点亮（协议从第一天定型，前端不随步骤演进改形状）。 */
export interface ScreenChannelState {
  status: "off" | "active";
  paused: boolean;
  opened_at: number | null;
  hud_monitor: number;
  /** HUD 工具栏窗 + 红边框窗是否就绪（主线程创建成功后 true；失败/未建 false） */
  hud_ready: boolean;
  attached: ScreenChannelAttached[];
  holder: string | null;
  queue: string[];
  human_active: boolean;
  /** 写件执行中（B7 写操作避让：HUD 自动收缩 + 点击穿透） */
  writing: boolean;
  screenshot_count: number;
}

// ============================================================================
// 配置提案事件
// ============================================================================

export type SensitivityTier = "low" | "medium" | "redline";

export interface ProposalActionCreateAgent {
  action: "create_agent";
  id: string;
  name: string;
  provider: string;
  model: string;
  api_key: string;  // 总是 "__SLOT__"
  base_url?: string | null;
  system_prompt?: string | null;
  temperature?: number | null;
  max_tokens?: number | null;
  enabled_tools?: string[] | null;
  /** 工具集范围（组选择三态：group:组键 / server:配置id / 裸工具名） */
  tool_scopes?: string[] | null;
  workspace_path?: string | null;
  model_profile_id?: string | null;
}

export interface ProposalActionUpdateAgent {
  action: "update_agent";
  agent_id: string;
  name?: string | null;
  provider?: string | null;
  model?: string | null;
  system_prompt?: string | null;
  base_url?: string | null;
  temperature?: number | null;
  max_tokens?: number | null;
  enabled_tools?: string[] | null;
  /** 工具集范围（同 CreateAgent；空数组 = 摘除恢复全开，null = 不改） */
  tool_scopes?: string[] | null;
  workspace_path?: string | null;
  /** Word 文档样式偏好（自由文字块；空串 = 摘除 yaml 块） */
  word_style_profile?: string | null;
  model_profile_id?: string | null;
}

export type ProposalAction = ProposalActionCreateAgent | ProposalActionUpdateAgent;

export interface ConfigProposalPayload {
  request_id: string;
  conversation_id: string;
  message_id: string;
  tool_use_id: string;
  sensitivity: SensitivityTier;
  action: ProposalAction;
  summary: string;
}

export interface ConfigProposalResponse {
  request_id: string;
  decision: "approved" | "modified" | "rejected";
  changes?: Record<string, string>;
  reason?: string;
}

// ============================================================================
// UserPreferences
// ============================================================================

export interface UserPreferences {
  default_agent_id?: string | null;
  default_template_id?: string | null;
  on_startup?: string;
  language?: string;
  theme?: string;
  code_theme?: string;
  font_size?: number;
  default_provider?: string | null;
  send_shortcut?: string | null;
  auto_scroll?: boolean | null;
  auto_render?: boolean | null;
  auto_timestamp?: boolean | null;
  keyboard_shortcuts?: Record<string, string> | null;
  timezone?: string;
  default_workspace_path?: string | null;
  embedding_provider?: string;
  embedding_model?: string;
  embedding_api_key?: string;
  embedding_base_url?: string;
  /** Phase B 视觉读取（旧四键，仅读侧兼容回落——vision_config 缺失时拼成单条目） */
  vision_provider?: string;
  vision_model?: string;
  vision_api_key?: string;
  vision_base_url?: string;
  /** 视觉读取条目链（两档制）：Some=新格式权威（[] = 显式清空）；null/undefined=回落旧四键 */
  vision_config?: VisionConfigEntry[] | null;
  /** 视觉引用链（ModelProfile Phase 1）：Some=权威（[] = 显式清空）；null/undefined=回落 vision_config/旧四键 */
  vision_profile_ids?: string[] | null;
  /** 语义检索引用（ModelProfile Phase 1）：Some=权威；null/undefined=回落 embedding 四键 */
  embedding_profile_id?: string | null;
  router_model_profile_id?: string | null;
}

/** 视觉读取配置的一个条目（主模型或降级模型，按序尝试、首个成功即用） */
export interface VisionConfigEntry {
  provider: string;
  model: string;
  api_key: string;
  /** 自定义端点（可选；空=按 provider 推导官方 OpenAI 兼容端点） */
  base_url?: string | null;
}

// ============================================================================
// ModelProfile（模型配置实体，Phase 1）
// ============================================================================

/** 模型配置（前端 DTO；永不含 key 明文——key 在 Stronghold 槽位 profile:{id}） */
export interface ModelProfile {
  id: string;
  alias: string;
  provider: string;
  model: string;
  /** 空 = 按注册表推导端点 */
  base_url?: string | null;
  sort_order: number;
  created_at: string;
  updated_at: string;
  /** 是否已配置 API Key（免 key 厂商恒 true） */
  has_api_key: boolean;
  /** 健康状态 slug（ProfileHealth 契约：ok/quota/auth/rate_limited/network/
   *  model_not_found/unknown）；null = 从未真实调用过（不冒充正常） */
  last_health?: string | null;
  /** 最后一次调用的失败原文（截断 300 字符；成功 = null）——hover 诊断用 */
  last_health_detail?: string | null;
  /** 最后一次调用时间（DB UTC 串） */
  last_health_at?: string | null;
}

/** 创建入参（id 由后端生成） */
export interface NewModelProfile {
  alias: string;
  provider: string;
  model: string;
  api_key: string;
  base_url?: string | null;
}

/** 部分更新入参。base_url 三态（与 AgentUpdate 对齐）：
 *  null/缺省=不改 / JSON null=清空 / 值=设定 */
export interface ModelProfileUpdate {
  id: string;
  alias?: string;
  provider?: string;
  model?: string;
  api_key?: string;
  base_url?: string | null;
  sort_order?: number;
}

/** 轮换 key 入参 */
export interface RotateProfileKey {
  profile_id: string;
  api_key: string;
  base_url?: string | null;
}

// ============================================================================
// MCP Server
// ============================================================================

export type McpTrustLevel = "trusted" | "untrusted";

/** MCP 传输类型：stdio（本地子进程）/ http（streamable HTTP）/ sse（Server-Sent Events） */
export type McpTransport = "stdio" | "http" | "sse";

/** MCP Server 配置（与后端 McpServerConfig 对齐） */
export interface McpServer {
  id: string;
  name: string;
  description: string;
  command: string;
  args: string[];
  env: Record<string, string>;
  enabled: boolean;
  trust_level: McpTrustLevel;
  scope: string;
  /** 运行时类型：恒为 system（走系统 PATH） */
  runtime_kind: "system";
  /** 传输类型：stdio / http / sse（默认 stdio）；顶层路由，runtime_kind 仅 stdio 时生效 */
  transport: McpTransport;
  /** http/sse 远程端点 URL（stdio 时为 null） */
  url: string | null;
  /** http/sse 自定义请求头（如 Authorization），stdio 时为空对象 */
  headers: Record<string, string>;
  /** OpenAI 合规命名空间索引：工具名 = `t{tool_index}_{tool}`；后端自动分配、不可变 */
  tool_index?: number;
  created_at: string;
  updated_at: string;
}

/** MCP Server 运行时状态快照（后端 ServerSnapshot 对齐） */
export interface McpServerSnapshot {
  id: string;
  name: string;
  description: string;
  command: string;
  args: string[];
  env: Record<string, string>;
  enabled: boolean;
  trust_level: McpTrustLevel;
  scope: string;
  /** 运行时类型：恒为 system（走系统 PATH） */
  runtime_kind: "system";
  /** 传输类型：stdio / http / sse */
  transport: McpTransport;
  /** http/sse 远程端点 URL（stdio 时为 null） */
  url: string | null;
  /** http/sse 自定义请求头 */
  headers: Record<string, string>;
  /** OpenAI 合规命名空间索引（见 McpServer.tool_index） */
  tool_index?: number;
  /** 运行时状态 */
  status: "disabled" | "starting" | "running" | "failed";
  /** running 时的工具数 */
  tool_count: number | null;
  /** running 时的工具列表 */
  tools: McpToolDef[] | null;
  /** failed 时的错误信息 */
  error: string | null;
  created_at: string;
  updated_at: string;
}

/** 创建 MCP Server 入参 */
export interface NewMcpServer {
  id: string;
  name: string;
  description?: string;
  command: string;
  args?: string[];
  env?: Record<string, string>;
  enabled?: boolean;
  trust_level?: McpTrustLevel;
  scope?: string;
  /** 传输类型，默认 stdio */
  transport?: McpTransport;
  /** http/sse 远程端点 URL */
  url?: string | null;
  /** http/sse 自定义请求头 */
  headers?: Record<string, string>;
}

/** 更新 MCP Server 入参 */
export interface McpServerUpdate {
  id: string;
  name?: string;
  description?: string;
  command?: string;
  args?: string[];
  env?: Record<string, string>;
  enabled?: boolean;
  trust_level?: McpTrustLevel;
  scope?: string;
  transport?: McpTransport;
  url?: string | null;
  headers?: Record<string, string>;
}

/** MCP Server 提供的工具定义（来自 tools/list） */
export interface McpToolDef {
  name: string;
  description: string;
  input_schema: unknown;
}

// =========================================================================
// 知识库（RAG v1，约定单库模型：global / agent 级别各一个，directory 系统推导）
// =========================================================================

/** 知识库（按级别约定存在） */
export interface Kb {
  id: string;
  name: string;
  /** 'agent' | 'project' | 'global' */
  scope: string;
  /** agent_id / project_id；global 时为 null */
  owner_id: string | null;
  /** 监听的知识库目录绝对路径（系统按约定推导，不让用户填） */
  directory: string;
  enabled: boolean;
  created_at: string;
  updated_at: string;
}

/** 知识库文档（索引项） */
export interface KbDocument {
  id: string;
  kb_id: string;
  /** 相对 kb.directory 的路径 */
  file_path: string;
  title: string;
  summary: string;
  /** JSON 数组字符串，如 '["rust","tauri"]' */
  tags: string;
  content_hash: string | null;
  file_mtime: string | null;
  indexed_at: string;
}

/** 重建索引的统计 */
export interface IndexStats {
  indexed: number;
  skipped: number;
  deleted: number;
}

/** 某 KB 的统计（文档数 + chunk 向量进度） */
export interface KbStats {
  total_documents: number;
  total_chunks: number;
  embedded_chunks: number;
}

/** 全量重建 embedding 的统计 */
export interface RebuildStats {
  kbs: number;
  chunks: number;
}

// =========================================================================
// 定时任务（0.9.3，migration 57）——设计真相源 docs/scheduled-tasks-design.md
// =========================================================================

/** 调度档位：once | daily | weekly | interval | cron（schedule_data JSON 载荷见下） */
export type TaskScheduleKind = "once" | "daily" | "weekly" | "interval" | "cron";

/** 档位 JSON 载荷（按 kind 取对应形态；weekly 的 weekdays 为 0-6，0=周一） */
export interface TaskScheduleData {
  /** once：'YYYY-MM-DD HH:MM:SS' */
  at?: string;
  /** daily/weekly：'HH:MM' */
  time?: string;
  /** weekly：命中日 0-6（0=周一） */
  weekdays?: number[];
  /** interval：分钟（后端钳制 ≥10） */
  minutes?: number;
  /** cron：6/7 域表达式 */
  expr?: string;
}

export interface ScheduledTask {
  id: string;
  name: string;
  agent_id: string;
  schedule_kind: TaskScheduleKind;
  schedule_data: string;
  prompt: string;
  /** NULL = 专属会话懒建（首跑物化时创建并回写） */
  target_conv_id: string | null;
  /** run_once | skip（错过语义） */
  miss_policy: string;
  /** NULL = 不转发 */
  deliver_to_conv_id: string | null;
  /** 无人值守预授权：none | commands | all */
  preauth: string;
  enabled: number;
  /** 本地时间 'YYYY-MM-DD HH:MM:SS'；NULL = 无后续计划，不代表上次执行成功 */
  next_run: string | null;
  last_run_at: string | null;
  created_at: string;
  updated_at: string;
}

/** 执行记录（task_runs）——执行日志页数据源 */
export interface TaskRun {
  id: string;
  task_id: string;
  conv_id: string | null;
  /** running | done | error | stopped | missed；done 仅表示正常结束 */
  status: string;
  summary: string | null;
  error: string | null;
  started_at: string;
  finished_at: string | null;
}

/** 设置页列表视图：任务 + 最近一次执行（后端 serde flatten） */
export interface ScheduledTaskView extends ScheduledTask {
  last_run: TaskRun | null;
}

/** 侧栏快速入口：跨任务最近执行（含任务名） */
export interface RecentTaskRun {
  run_id: string;
  task_id: string;
  task_name: string;
  status: string;
  summary: string | null;
  /** 未完成/停止原因；旧负载可能缺省，summary 仍保留部分输出。 */
  error?: string | null;
  started_at: string;
  finished_at: string | null;
}
