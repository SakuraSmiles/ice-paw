// useTrajectory — 会话事件流 → 轨迹表格行模型（dsh inspection-ledger 风格）
//
// 数据层两条线：
// 1. buildRows(events, opts) 纯函数：seq 正序扁平事件 → 表格行（turn 分割头 +
//    单行事件 + 折叠摘要行）。核心取舍：**不嵌套聚合**（旧 groupTurns 的
//    rounds 结构退役）——dsh 的启示是「紧凑事件表保留因果结构，深度进检查器」，
//    扁平 seq 序天然就是因果序。
// 2. useTrajectory() composable：尾部优先分页拉取（大会话只载最新 PAGE 条，
//    「加载更早」用最小 seq 作游标向前翻），暴露响应式状态。
//
// 关键语义（已核实生产 emitter，见 harness/event_log.rs + loop_engine/tool_executor）：
// - assistant_message 同 (turn_id, message_id) 多条 = supersede（自动续写）→ 只保留最后一条
// - tool_execution 事件自含 arguments/result/duration_ms/is_error，单源无需跨查
// - tool_result_message 是 DB 结果行侧的镜像（tool_execution 已含结果）→ 不生成行
// - turn_context / turn_ended 折进 turn 分割头（配置与终止摘要常驻可见，全量进检查器）
// - 类型筛选：hiddenKinds 细筛键集合（默认藏三类辅助事件；「仅对话」预设与「类型」
//   多选下拉操纵同一状态，见 FILTER_GROUPS / DEFAULT_HIDDEN）
import { ref } from "vue";
import { bridge } from "../api/bridge";
import { formatDateLabel } from "../utils/time";
import { shortCode } from "../utils/refs";
import { nextRouterTurnStatus, routerDecisionSummary, routerModelCallSummary, type RouterTurnStatus } from "../utils/routerDecision";
import { createEarlierPagination } from "./earlierPagination";
import type {
  AssistantMessagePayload,
  ChannelCoordinatorPayload,
  ChannelElectionPayload,
  ChannelMentionPayload,
  ContentBlock,
  ContextBreakdownPayload,
  CrossSessionMessagePayload,
  CrossSessionMessageSettledPayload,
  MessageDiscardedPayload,
  MessageErrorPayload,
  ModalAdaptedPayload,
  HookInjectedPayload,
  ModelSwitchPayload,
  SessionEvent,
  SummaryPayload,
  ToolExecutionPayload,
  TurnContextPayload,
  TurnEndedPayload,
  UserMessagePayload,
  PlanUpdatedPayload,
  WorkerSpawnedPayload,
  WorkerLifecyclePayload,
} from "../types";

// =========================================================================
// 行模型
// =========================================================================

/** 行 kind：日志 kind 的 UI 投影（徽章文案 + 颜色语义） */
type RowKind = "user" | "assistant" | "tool" | "summary" | "plan" | "error" | "discarded" | "switch" | "cross" | "aux";

const ROW_KIND_LABELS: Record<RowKind, string> = {
  user: "USER",
  assistant: "ASSISTANT",
  tool: "TOOL",
  summary: "SUMMARY",
  plan: "PLAN",
  error: "ERROR",
  discarded: "DISCARD",
  switch: "SWITCH",
  cross: "CROSS",
  aux: "AUX",
};

// =========================================================================
// 类型筛选模型（「仅对话」预设 + 「类型」多选下拉 = 同一 hiddenKinds 状态的两个视图）
// =========================================================================

/** 细筛键：RowKind 的展开——aux 折叠的三类（附件落库/视觉适配/钩子注入）各归各键 */
export type FilterKey =
  | "user"
  | "assistant"
  | "tool"
  | "error"
  | "summary"
  | "plan"
  | "discarded"
  | "model_switch"
  | "cross_session"
  | "channel"
  | "worker"
  | "attachment_stored"
  | "modal_adapted"
  | "hook_injected";

/** 默认隐藏集：三类辅助事件（低频审计信息；与旧 showAux=false 行为等价） */
export const DEFAULT_HIDDEN: FilterKey[] = ["attachment_stored", "modal_adapted", "hook_injected"];

/** 「类型」下拉的分组与中文文案（4 组 14 键；TrajectoryToolbar 与 ProjectTimeline 共用） */
export const FILTER_GROUPS: { label: string; items: { key: FilterKey; label: string }[] }[] = [
  { label: "对话", items: [{ key: "user", label: "用户消息" }, { key: "assistant", label: "回复消息" }] },
  { label: "过程", items: [{ key: "tool", label: "工具调用" }, { key: "error", label: "错误" }] },
  { label: "记录", items: [{ key: "summary", label: "摘要" }, { key: "plan", label: "计划" }, { key: "discarded", label: "废弃轮" }, { key: "model_switch", label: "模型切换" }, { key: "cross_session", label: "跨会话来件" }, { key: "channel", label: "频道协作" }, { key: "worker", label: "临时工作者" }] },
  { label: "辅助", items: [{ key: "attachment_stored", label: "附件落库" }, { key: "modal_adapted", label: "视觉适配" }, { key: "hook_injected", label: "钩子注入" }] },
];

/** 扁平键序（「仅对话」预设等全量计算用） */
export const FILTER_KEYS: FilterKey[] = FILTER_GROUPS.flatMap((g) => g.items.map((it) => it.key));

/** 事件 kind → 细筛键。无键 = 折进头/镜像 kind（与 summarizeEvent 返回 null 的集合一致）。
 *  ⚠️ 新增生成行的事件 kind 时与 summarizeEvent 的 case 两边一起补（测试有结构锁）。 */
const EV_KIND_TO_FILTER: Record<string, FilterKey> = {
  user_message: "user",
  assistant_message: "assistant",
  tool_execution: "tool",
  summary_created: "summary",
  summary_updated: "summary",
  plan_updated: "plan",
  message_error: "error",
  message_discarded: "discarded",
  model_switch: "model_switch",
  cross_session_message: "cross_session",
  cross_session_message_settled: "cross_session",
  channel_election: "channel",
  channel_coordinator: "channel",
  channel_router_migrated: "channel",
  channel_mention: "channel",
  router_decision: "channel",
  router_attachment_access: "channel",
  router_request_submitted: "channel",
  router_model_call: "channel",
  worker_spawned: "worker",
  worker_lifecycle: "worker",
  attachment_stored: "attachment_stored",
  modal_adapted: "modal_adapted",
  hook_injected: "hook_injected",
};

/** 「仅对话」预设：只留 用户消息 + 回复消息（turn 头骨架保留——统计/终止/⚠ 计数仍在） */
export function chatOnlyHidden(): Set<FilterKey> {
  return new Set(FILTER_KEYS.filter((k) => k !== "user" && k !== "assistant"));
}

/** 当前筛选是否恰为「仅对话」态（仅对话药丸亮态的派生判据——无第二状态源，
 *  用户在下拉里任何偏离预设的改动都会让药丸自动熄灭） */
export function isChatOnly(hidden: ReadonlySet<FilterKey>): boolean {
  return !hidden.has("user") && !hidden.has("assistant") && hidden.size === FILTER_KEYS.length - 2;
}

/** 加载窗口内各类型事件计数（「类型」下拉的信息气味；单遍，无字符串重活。
 *  supersede 的历史 assistant 会略抬高计数——气味数字，可接受） */
export function countByFilterKey(events: SessionEvent[]): Partial<Record<FilterKey, number>> {
  const out: Partial<Record<FilterKey, number>> = {};
  for (const ev of events) {
    const k = EV_KIND_TO_FILTER[ev.kind];
    if (k) out[k] = (out[k] ?? 0) + 1;
  }
  return out;
}

/** 筛选持久化（循 durationMode 先例；TrajectoryView 与 ProjectTimeline 共用同一 key，
 *  跨页同一心智模型） */
const HIDDEN_KINDS_KEY = "icepaw-traj-hidden-kinds";

export function loadHiddenKinds(): Set<FilterKey> {
  try {
    const raw = localStorage.getItem(HIDDEN_KINDS_KEY);
    if (raw == null) return new Set(DEFAULT_HIDDEN);
    const arr = JSON.parse(raw);
    if (!Array.isArray(arr)) return new Set(DEFAULT_HIDDEN);
    // 清洗：只认已知键（键词表演化后旧值自动剔除）；空数组是合法态（全显，区分于未存过）
    return new Set(arr.filter((k): k is FilterKey => FILTER_KEYS.includes(k)));
  } catch {
    return new Set(DEFAULT_HIDDEN);
  }
}

export function saveHiddenKinds(hidden: ReadonlySet<FilterKey>): void {
  try {
    localStorage.setItem(HIDDEN_KINDS_KEY, JSON.stringify([...hidden]));
  } catch {
    /* 隐私模式等写入失败静默——筛选退化为本次会话内生效 */
  }
}

/** 轮外段标记：不是对话轮的事件组——不占轮号、标签特殊化、无终止徽与「N 条回复」统计。
 *  仅剩跨会话来件（cross:）与统筹位变更两类轮外事实；频道链（chain:/election:）
 *  已归父进轮内（⑯：logicalTurnKey 剥前缀——接力/选举是轮内日志） */
type SpecialTurn = "cross" | "coordinator" | "channel-migration";

/** turn 分割头（较粗分割线 + 摘要：轮次号 · 终止原因 · 耗时 · 用量；点击折叠/展开） */
export interface TurnHeaderRow {
  type: "turn-header";
  key: string;
  turnKey: string;
  /** null = 事件纪元前的孤儿事件桶 */
  turnId: string | null;
  turnIndex: number;
  /**
   * 轮外段标记（specialOfEvent）：跨会话来件（cross:）/ 统筹位变更
   * （channel_coordinator 无 turn_id）。频道接力与选举（chain:/election:）已归父
   * 进轮内（⑯ logicalTurnKey 剥前缀——接力/选举是轮内日志，不单独成段）。
   */
  special: SpecialTurn | null;
  /** 旧版频道事实只作历史读取；缺少结束事实时不能表现为当前仍在执行。 */
  legacyChannelHistory?: boolean;
  seq: number;
  createdAt: string;
  collapsed: boolean;
  /** 搜索命中数（query 非空时用于头右侧显示） */
  matchCount: number;
  roundCount: number;
  toolCount: number;
  /** 本 turn message_error 计数（>0 时头右侧错误徽章，扫读定位异常轮） */
  errorCount: number;
  /** 墙钟耗时（首→末事件，ms；时间不可解析为 null） */
  turnMs: number | null;
  /** 与上一 turn 跨天时显示的日期标签（本地 MM-DD） */
  dateLabel: string | null;
  ended: TurnEndedPayload | null;
  /** Router 全流程事实，独立于模型 turn_ended；普通回合为 null。 */
  router?: RouterTurnStatus | null;
  context: TurnContextPayload | null;
  /** 上下文组成（③ 可观测化 context_breakdown 折头；null = 该回合无 usage
   *  （provider 间歇不回）或 0.7 批③前的旧回合——检查器对缺失不渲染该区） */
  breakdown: ContextBreakdownPayload | null;
}

/** 单行事件（30px 固定高：kind 徽章 + 单行摘要 + 尾随 token/耗时） */
export interface EventRow {
  type: "event";
  key: string;
  turnKey: string;
  seq: number;
  createdAt: string;
  /** 时间轴用毫秒时间戳（解析失败为 null → 不上图） */
  t: number | null;
  kind: RowKind;
  label: string;
  summary: string;
  isError: boolean;
  /** assistant 无正文、摘要取自思考内容（行渲染为斜体弱化：内心活动非发言） */
  thinkingDerived: boolean;
  /** 行内容含思考块（正文与思考共存 / 思考即摘要两形态）→ 渲染层出 Brain 图标 */
  isThinking: boolean;
  /** assistant 自动续写（supersede 后最后一条）→ 渲染层出 RotateCw 图标 */
  isContinuation: boolean;
  /** tool 行的执行耗时 / assistant 行的生成耗时；其余 null */
  durationMs: number | null;
  /** assistant 行的 token 计数；其余 null */
  tokens: number | null;
  /** 搜索命中（query 非空时：命中正常显示，未命中降透明度） */
  match: boolean;
  /** 原始事件（检查器直接读 payload，不再二次聚合） */
  event: SessionEvent;
  /** 生成中 ephemeral 行标记（流式临时观感行，不落库；落库行无此字段）。
   *  行渲染据此显示脉冲点；seq 恒 -1 不参与时间轴/选中联动 */
  streaming?: boolean;
}

/** 折叠态 = 只渲染 turn 头（头自带 统计/终止/用量，无需额外摘要行） */
export type TrajectoryRow = TurnHeaderRow | EventRow;

interface BuildRowsOptions {
  /** 已折叠的 turn key 集合（搜索时忽略——强制展开以呈现命中） */
  collapsedTurns: Set<string>;
  /** 隐藏的事件类型（细筛键集合；默认集 = 三类辅助事件，见 DEFAULT_HIDDEN） */
  hiddenKinds: ReadonlySet<FilterKey>;
  /** 搜索词（大小写不敏感子串；命中 summary 或 payload 序列化文本） */
  query: string;
  /** 窗口前（seq 更早一侧）的全局轮次数（M3：尾部优先分页下首屏轮号不从 1 起） */
  turnOffset: number;
}

const NULL_TURN = "__orphan__";

/**
 * 逻辑轮键（⑯ 渲染层归父）：频道接力链（`chain:{链头用户消息id}`）与频道选举
 * （`election:{发起消息id}`）的锚本就是链头用户消息 id——剥前缀归父，整条接力链
 * 连成一个连续轮组（一个头、统计/耗时全链聚合、折叠一把收；接力/选举事件成为
 * 轮内 CROSS 行）。其余键原样透传（null 保持 null）。项目时间线的 scopeTurnKeys
 * 形态带 `${session_id}::` 前缀——剥前缀归父后重组（`s1::chain:m1` → `s1::m1`）。
 */
export function logicalTurnKey(tk: string | null): string | null {
  if (tk == null) return null;
  const cut = tk.indexOf("::");
  const scope = cut >= 0 ? tk.slice(0, cut + 2) : "";
  const bare = cut >= 0 ? tk.slice(cut + 2) : tk;
  if (bare.startsWith("chain:") || bare.startsWith("election:")) {
    return scope + bare.slice(bare.indexOf(":") + 1);
  }
  return tk;
}

/**
 * 特殊 turn_key 谓词：跨会话来件（`cross:{message_id}`）不是对话轮——它与成员/
 * 消费回合在时间线上交错出现（同 turn_key 非连续多段）。buildRows 对轮外段不占
 * 轮号、头标签特殊化、无 turn_ended 不渲染假「进行中」。频道链的 chain:/election:
 * 不在此列（归父进轮内，见 logicalTurnKey）。
 * 项目时间线的 scopeTurnKeys 形态带 `${session_id}::` 前缀——先剥前缀再判。
 */
export function specialTurnOf(tk: string | null): SpecialTurn | null {
  if (tk == null) return null;
  const bare = tk.includes("::") ? tk.slice(tk.indexOf("::") + 2) : tk;
  if (bare.startsWith("cross:")) return "cross";
  return null;
}

/**
 * 事件级轮外判定（specialTurnOf 的超集）：统筹位变更事件（channel_coordinator）
 * 是轮外事实，emitter 落 turn_id=NULL——单看 turn_key 判不出，须看 kind。
 * 三处轮号口径（buildRows / View stats / Timeline buildSpans）统一走此谓词；
 * 归组键（tk）则三处统一先过 logicalTurnKey。
 */
export function specialOfEvent(ev: Pick<SessionEvent, "kind" | "turn_id">): SpecialTurn | null {
  if (ev.turn_id == null && ev.kind === "channel_coordinator") return "coordinator";
  if (ev.kind === "channel_router_migrated") return "channel-migration";
  return specialTurnOf(ev.turn_id);
}

/**
 * 搜索文本缓存（M2）：key = 事件对象引用。append-only 保证同一对象的 payload
 * 不可变；增量拼接/翻页时旧对象引用复用，切会话后旧数组整体替换 → WeakMap 自动
 * 回收。若无此缓存，每次 buildRows（折叠/开关/搜索词变化）都全量 JSON.stringify
 * 所有 payload——千轮会话（万级事件 × 含 thinking 全文的 payload）是可见卡顿源。
 * 非搜索态完全跳过构造（原实现即使 query="" 也 stringify）。
 */
const searchTextCache = new WeakMap<SessionEvent, string>();

/** 轮头日期标签（今天/昨天/M月D日，用户偏好时区；失败返回 ""，不参与跨天比较） */
function localDate(iso: string): string {
  return formatDateLabel(iso) ?? "";
}

/** 取首行文本（摘要用；去 Markdown 标记的最小努力：直接裁首个换行） */
function firstLine(s: string | null | undefined, max = 120): string {
  if (!s) return "";
  const line = s.split("\n", 1)[0].trim();
  return line.length > max ? `${line.slice(0, max)}…` : line;
}

function compactJson(s: string, max = 80): string {
  const t = s.replace(/\s+/g, " ").trim();
  return t.length > max ? `${t.slice(0, max)}…` : t;
}

/** 换档原因 slug → 中文（与后端 fallback_trigger 分类表对齐；未知 slug 原样透出） */
const SWITCH_REASON_LABELS: Record<string, string> = {
  quota: "额度耗尽",
  rate_limited: "限流重试耗尽",
  network: "端点不可达",
};

function summarizeEvent(ev: SessionEvent): { kind: RowKind; summary: string; isError: boolean; durationMs: number | null; tokens: number | null; thinkingDerived: boolean; isThinking: boolean; isContinuation: boolean } | null {
  switch (ev.kind) {
    case "user_message": {
      const p = ev.payload as UserMessagePayload;
      // 块构成徽标（图片/文档/引用）：轨迹行扫读「这条消息装了什么」。正文与
      // 徽标并存（正文截短），纯附件消息（content 空）时徽标即摘要——旧实现
      // 只统计图片，引用/文档消息在轨迹里只剩一行 "[图片 ×N]" 甚至空摘要。
      const blocks = p.blocks ?? [];
      const count = (t: string) => blocks.filter((b) => b.type === t).length;
      const tags: string[] = [];
      if (count("image")) tags.push(`图片 ×${count("image")}`);
      if (count("attachment")) tags.push(`文档 ×${count("attachment")}`);
      if (count("reference")) tags.push(`引用 ×${count("reference")}`);
      const tag = tags.length ? ` [${tags.join(" · ")}]` : "";
      const text = firstLine(p.content, 80);
      const summary = `${text}${tag}`.trim() || "(空消息)";
      return { kind: "user", summary, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "assistant_message": {
      const p = ev.payload as AssistantMessagePayload;
      const text = firstLine(p.content);
      const hasThinking = !!p.blocks?.some((b) => b.type === "thinking");
      const thinkBlock = p.blocks?.find((b): b is Extract<ContentBlock, { type: "thinking" }> => b.type === "thinking");
      const thinkText = thinkBlock ? firstLine(thinkBlock.thinking, 100) : "";
      const hasToolUse = !!p.blocks?.some((b) => b.type === "tool_use");
      // thinking 与正文可共存（extended thinking：[thinking..., text...]）。
      // 无正文的常见形态：思考完直接调工具 / 流式中途冻结。
      // 思考/续写前缀符号（💭/↻）已退役（系统级零 emoji）：标记走结构化字段
      // isThinking / isContinuation，渲染层（TrajectoryTable）按标记出 Lucide 图标。
      let summary: string;
      let thinkingDerived = false;
      let isThinking = false;
      if (text) {
        summary = text;
        isThinking = hasThinking;
      } else if (thinkText) {
        summary = thinkText; // 思考即摘要——它就是本行最有信息量的内容
        thinkingDerived = true;
        isThinking = true;
      } else if (hasToolUse) {
        summary = "(仅工具调用)";
      } else {
        summary = "(无文本输出)";
      }
      return {
        kind: "assistant",
        summary,
        isError: false,
        durationMs: p.duration_ms ?? null,
        tokens: p.token_count ?? null,
        thinkingDerived,
        isThinking,
        isContinuation: !!p.continuation,
      };
    }
    case "tool_execution": {
      const p = ev.payload as ToolExecutionPayload;
      const args = compactJson(p.arguments);
      return {
        kind: "tool",
        summary: args ? `${p.tool_name}  ${args}` : p.tool_name,
        isError: p.is_error,
        durationMs: p.duration_ms,
        tokens: null,
        thinkingDerived: false,
        isThinking: false,
        isContinuation: false,
      };
    }
    case "summary_created":
    case "summary_updated": {
      const p = ev.payload as SummaryPayload;
      return { kind: "summary", summary: firstLine(p.content), isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "plan_updated": {
      const p = ev.payload as PlanUpdatedPayload;
      const done = p.items.filter((it) => it.status === "done").length;
      const first = firstLine(p.items[0]?.text ?? "");
      // 全量快照语义：每行即当时整个计划；首条目带上下文，进度给扫读锚点
      const summary = p.items.length === 0
        ? "已清空计划"
        : `${done}/${p.items.length}${first ? ` · ${first}` : ""}`;
      return { kind: "plan", summary, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "message_error": {
      const p = ev.payload as MessageErrorPayload;
      return { kind: "error", summary: `${p.kind}: ${firstLine(p.error, 160)}`, isError: true, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "message_discarded": {
      const p = ev.payload as MessageDiscardedPayload;
      return { kind: "discarded", summary: firstLine(p.reason, 160), isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "model_switch": {
      const p = ev.payload as ModelSwitchPayload;
      const reason = SWITCH_REASON_LABELS[p.reason] ?? p.reason;
      return {
        kind: "switch",
        summary: `切换 → ${p.to_alias}（${p.to_model}）· ${reason}`,
        isError: false,
        durationMs: null,
        tokens: null,
        thinkingDerived: false,
        isThinking: false,
        isContinuation: false,
      };
    }
    case "cross_session_message": {
      const p = ev.payload as CrossSessionMessagePayload;
      const reply = p.expect_reply ? " · 期待回复" : "";
      return {
        kind: "cross",
        summary: `来自「${p.source_conversation_title}」agent ${p.source_agent_name}${reply} · ${firstLine(p.content, 80)}`,
        isError: false,
        durationMs: null,
        tokens: null,
        thinkingDerived: false,
        isThinking: false,
        isContinuation: false,
      };
    }
    case "cross_session_message_settled": {
      const p = ev.payload as CrossSessionMessageSettledPayload;
      // by 词表：auto=投递即时/回合结束排空 · user-approval=收件箱批准 · user-refused=收件箱拒绝
      const BY_LABELS: Record<string, string> = {
        auto: "自动",
        "user-approval": "用户批准",
        "user-refused": "用户拒绝",
      };
      const by = BY_LABELS[p.by] ?? p.by;
      return {
        kind: "cross",
        summary: p.action === "consumed" ? `已消费（${by}）` : `已拒绝（${by}）`,
        isError: false,
        durationMs: null,
        tokens: null,
        thinkingDerived: false,
        isThinking: false,
        isContinuation: false,
      };
    }
    case "router_model_call": {
      const p = ev.payload;
      return { kind: "cross", summary: routerModelCallSummary(p), isError: p.status === "failed", durationMs: p.duration_ms,
        tokens: p.phase === "finished" && p.usage ? p.usage.prompt_tokens + p.usage.completion_tokens : null,
        thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "router_request_submitted": {
      const p = ev.payload;
      return { kind: "cross", summary: `协作任务转交：会话 #${shortCode(p.origin_conversation_id)} → 项目协作 #${shortCode(p.channel_conversation_id)}`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "router_attachment_access": {
      return { kind: "cross", summary: `获准读取 ${ev.payload.source_message_ids.length} 条来源消息的附件`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "router_decision": {
      const p = ev.payload;
      return { kind: "cross", summary: routerDecisionSummary(p), isError: p.phase === "failed" || p.action === "error", durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "channel_mention": {
      const p = ev.payload as ChannelMentionPayload;
      // 纯函数无 agent 名解析——成员以短码示（检查器有完整 payload）
      const tag = (id: string): string => `成员#${shortCode(id)}`;
      if (p.blocked_reason) {
        const act = p.broadcast ? "广播接令被拦" : "点名被拦";
        return { kind: "cross", summary: `${act}（${p.blocked_reason}）：${tag(p.to_agent_id)}`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
      }
      // from 空 + broadcast = 无 @ 广播由统筹者接令（非点名——生产实案：被误读
      // 成「用户 @ 过」）；from 空 + 非 broadcast = 用户真 @ 点名
      if (!p.from_agent_id && p.broadcast) {
        return { kind: "cross", summary: `广播 · ${tag(p.to_agent_id)} 接令（第 ${p.hop_index} 跳 · 余 ${p.chain_remaining}）`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
      }
      const from = p.from_agent_id ? `${tag(p.from_agent_id)} → ` : "";
      return { kind: "cross", summary: `${from}点名 ${tag(p.to_agent_id)} 接力（第 ${p.hop_index} 跳 · 余 ${p.chain_remaining}）`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "channel_election": {
      const p = ev.payload as ChannelElectionPayload;
      const tag = (id: string): string => `成员#${shortCode(id)}`;
      let summary: string;
      if (p.phase === "started") summary = "统筹者自选举发起";
      else if (p.phase === "vote") {
        summary = p.vote?.candidate_agent_id
          ? `投票：${tag(p.vote.voter_agent_id)} → ${tag(p.vote.candidate_agent_id)}`
          : `弃权：${tag(p.vote?.voter_agent_id ?? "")}`;
      } else {
        summary = p.result?.winner_agent_id
          ? `当选统筹者：${tag(p.result.winner_agent_id)}`
          : "全员弃权，统筹位空缺";
      }
      return { kind: "cross", summary: `旧版历史 · ${summary}`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "channel_coordinator": {
      const p = ev.payload as ChannelCoordinatorPayload;
      const tag = (id: string): string => `成员#${shortCode(id)}`;
      const ACTION_LABELS: Record<string, string> = {
        elected: "当选统筹者",
        appointed: "被指定为统筹者",
        removed: "统筹位被罢免",
        "failed-over": "统筹故障换帅至",
      };
      const label = ACTION_LABELS[p.action] ?? p.action;
      const who = p.agent_id ? tag(p.agent_id) : "空缺";
      return { kind: "cross", summary: `旧版历史 · ${who} ${label}`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "channel_router_migrated":
      return { kind: "cross", summary: "旧频道已升级为 Router；历史消息保留，之前未完成的任务可引用后重新发送继续", isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    case "worker_spawned": {
      const p = ev.payload as WorkerSpawnedPayload;
      return {
        kind: "cross",
        summary: `临时工作者出生：${p.purpose}（工具面 ${p.tool_scopes?.length ?? 0} 件 · ${p.approval === "card" ? "经用户批准" : "只读自动放行"}）`,
        isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false,
      };
    }
    case "worker_lifecycle": {
      const p = ev.payload as WorkerLifecyclePayload;
      const cost = p.billed_tokens != null ? ` · 计费 ${Intl.NumberFormat("zh-CN").format(p.billed_tokens)} tok` : "";
      if (p.state === "ready") {
        return {
          kind: "cross",
          summary: `临时工作者完成（${p.finish_reason}${cost}）：${p.acceptance ?? ""}`,
          isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false,
        };
      }
      return {
        kind: "cross",
        summary: `临时工作者失败（${p.finish_reason}${cost}）`,
        isError: true, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false,
      };
    }
    case "modal_adapted": {
      const p = ev.payload as ModalAdaptedPayload;
      return { kind: "aux", summary: `视觉适配 ${p.stage}/${p.mode} ×${p.items?.length ?? 0}`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "hook_injected": {
      const p = ev.payload as HookInjectedPayload;
      return { kind: "aux", summary: `钩子注入 ${p.point}`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    case "attachment_stored": {
      const items = (ev.payload as { items?: unknown[] }).items;
      const n = Array.isArray(items) ? items.length : 0;
      return { kind: "aux", summary: `附件落库 ×${n}`, isError: false, durationMs: null, tokens: null, thinkingDerived: false, isThinking: false, isContinuation: false };
    }
    default:
      // turn_context / turn_ended / context_breakdown 折进头；tool_result_message 是结果行镜像（工具行已含结果）
      return null;
  }
}

/**
 * 回合连续性重排（Steer 插话交错引入的「真→真→同真」）。1v1 回合模型假定非特殊
 * turn_id 会话内不交错，但 Steer 的插话打断把新回合的用户消息在旧回合 soft-cancel
 * 完成前就物化落库（新回合 user_message 先于旧回合 turn_ended），造成两个普通
 * turn_id 的事件在 seq 上交错——按 seq 顺序归组会切出「第 6 轮 / 第 7 轮 / 第 6
 * 轮 / 第 7 轮」的重复头。
 *
 * 修法 = 呈现层按轮归组：特殊段（cross: 与 turn_id=NULL 的 channel_coordinator，
 * specialOfEvent）是穿插在回合间的行为事实，作为「屏障」保持原位（重排不跨过它
 * 们）；屏障之间的连续非特殊事件按「逻辑轮键首见」聚成连续块（块内仍按 seq 升序
 * → supersede/墙钟跨度口径不变）。串行回合零交错 → 重排是恒等 no-op；Steer 交错 →
 * 旧回合尾（含 turn_ended）折回旧回合头，两轮各成连续一段。时间线（buildSpans）是
 * 时间轴定位视图，保持 seq 序不重排（重叠如实呈现），与表格的「轮连续性」分工。
 */
function orderTurnEvents(events: SessionEvent[]): SessionEvent[] {
  // 分段：特殊事件为屏障，屏障之间是一段连续非特殊事件
  const runs: SessionEvent[][] = [];
  const specials: SessionEvent[] = []; // 屏障事件，保持原序
  const marks: number[] = []; // specials[i] 落库时其前已完成的 run 数（重插槽位）
  let cur: SessionEvent[] = [];
  for (const ev of events) {
    if (specialOfEvent(ev) != null) {
      if (cur.length) runs.push(cur);
      cur = [];
      specials.push(ev);
      marks.push(runs.length);
    } else {
      cur.push(ev);
    }
  }
  if (cur.length) runs.push(cur);

  // 段内：按逻辑轮键首见位置稳定分组（同轮连续、轮内保段内原相对序）。组序用段内
  // 首见「位置」而非 seq 值——项目流 seq 按会话独立编号可重复，值比较会把两会话同
  // seq 的组序打平交错；位置序恒全序、免 sort 比较器留平局。
  for (const run of runs) {
    if (run.length < 2) continue;
    const order: string[] = [];
    const groups = new Map<string, SessionEvent[]>();
    for (const ev of run) {
      const tk = logicalTurnKey(ev.turn_id) ?? NULL_TURN;
      let g = groups.get(tk);
      if (!g) {
        g = [];
        groups.set(tk, g);
        order.push(tk);
      }
      g.push(ev);
    }
    let w = 0;
    for (const tk of order) for (const ev of groups.get(tk)!) run[w++] = ev;
  }

  // 重组：屏障按原序插回（先 drain 到 barrier 前的 run，再放 barrier，续）
  const out: SessionEvent[] = [];
  let r = 0;
  for (let i = 0; i < specials.length; i++) {
    while (r < marks[i]) out.push(...runs[r++]);
    out.push(specials[i]);
  }
  while (r < runs.length) out.push(...runs[r++]);
  return out;
}

/**
 * seq 正序事件流 → 表格行。纯函数。
 *
 * 输入假定已按 seq 升序（list_session_events 的保证）。
 */
export function buildRows(events: SessionEvent[], opts: BuildRowsOptions): TrajectoryRow[] {
  const q = opts.query.trim().toLowerCase();
  // 回合连续性重排：普通轮交错（Steer 插话）折回连续段；特殊段屏障保持原位
  events = orderTurnEvents(events);

  // 预扫：supersede 索引（同 (turn,message) 的 assistant 取最后一条）+ turn 统计
  const lastIndexOf = new Map<string, number>();
  const turnStats = new Map<
    string,
    {
      roundIds: Set<string>;
      toolCount: number;
      errorCount: number;
      ended: TurnEndedPayload | null;
      router: RouterTurnStatus | null;
      legacyChannelHistory: boolean;
      context: TurnContextPayload | null;
      breakdown: ContextBreakdownPayload | null;
      firstSeq: number;
      createdAt: string;
      firstAtMs: number;
      lastAtMs: number;
    }
  >();
  for (let i = 0; i < events.length; i++) {
    const ev = events[i];
    const tk = ev.kind === "channel_router_migrated" ? `migration:${ev.session_id}:${ev.seq}` : logicalTurnKey(ev.turn_id) ?? NULL_TURN;
    if (ev.kind === "assistant_message") {
      lastIndexOf.set(`${tk}|${ev.message_id ?? `__seq${ev.seq}`}`, i);
    }
    let st = turnStats.get(tk);
    if (!st) {
      st = { roundIds: new Set(), toolCount: 0, errorCount: 0, ended: null, router: null, legacyChannelHistory: false, context: null, breakdown: null, firstSeq: ev.seq, createdAt: ev.created_at, firstAtMs: Number.NaN, lastAtMs: Number.NaN };
      turnStats.set(tk, st);
    }
    const tMs = Date.parse(ev.created_at);
    if (Number.isFinite(tMs)) {
      if (!Number.isFinite(st.firstAtMs)) st.firstAtMs = tMs;
      st.lastAtMs = tMs;
    }
    if (ev.kind === "assistant_message") st.roundIds.add(ev.message_id ?? `__seq${ev.seq}`);
    else if (ev.kind === "tool_execution") st.toolCount += 1;
    else if (ev.kind === "message_error") st.errorCount += 1;
    else if (ev.kind === "turn_ended") st.ended = ev.payload as TurnEndedPayload;
    else if (ev.kind === "router_decision") st.router = nextRouterTurnStatus(st.router, ev.payload);
    else if (ev.kind === "channel_election" || ev.kind === "channel_coordinator") st.legacyChannelHistory = true;
    else if (ev.kind === "turn_context") st.context = ev.payload as TurnContextPayload;
    else if (ev.kind === "context_breakdown") st.breakdown = ev.payload as ContextBreakdownPayload;
  }

  const rows: TrajectoryRow[] = [];
  let currentTurnKey: string | null = null;
  let currentHeader: TurnHeaderRow | null = null;
  // M3：窗口前还有更早分页时，窗口内首桶不是全局第 0 轮——从偏移起算
  let turnIndex = opts.turnOffset - 1;
  // 轮号按「新逻辑轮键首见」递增（⑯：chain:/election: 归父进轮内——整条接力链
  // 一个连续段一个头、统计/耗时全链聚合；轮外仅 cross:/coordinator。二段头仅在
  // coordinator 轮外段插进链中时出现（同键重入复用首段号）；晚到 chain 段与 Steer
  // 插话交错的普通轮已由 orderTurnEvents 折回连续段，不再产生二段头。与后端
  // count_turns_before 的 DISTINCT 口径对齐）
  const seenTurns = new Map<string, number>();
  let prevDate = ""; // 跨天检测：仅日期变化时在头上标 MM-DD
  // 折叠时暂存本 turn 的事件行（搜索需要 matchCount，先攒后放）
  let pendingRows: EventRow[] = [];

  function flushTurn() {
    if (!currentHeader) return;
    const matchCount = pendingRows.reduce((n, r) => n + (r.match ? 1 : 0), 0);
    currentHeader.matchCount = matchCount;
    // 折叠（非搜索态）：只留头——头自带「N 条回复 · M 次工具」统计，不再补摘要行
    if (!(q === "" && currentHeader.collapsed)) rows.push(...pendingRows);
    pendingRows = [];
  }

  for (let i = 0; i < events.length; i++) {
    const ev = events[i];
    const tk = ev.kind === "channel_router_migrated" ? `migration:${ev.session_id}:${ev.seq}` : logicalTurnKey(ev.turn_id) ?? NULL_TURN;

    if (tk !== currentTurnKey) {
      flushTurn();
      const st = turnStats.get(tk)!;
      const special = specialOfEvent(ev);
      // 同轮二段（频道接力链的后续成员回合）：turn_id 已见过 → 复用首段号不重占
      const secondSeg = special == null && seenTurns.has(tk);
      let idx = turnIndex;
      if (special == null && !secondSeg) {
        turnIndex += 1;
        seenTurns.set(tk, turnIndex);
        idx = turnIndex;
      } else if (secondSeg) {
        idx = seenTurns.get(tk)!;
      }
      currentTurnKey = tk;
      // 交错段（轮外 cross: 同键多段、同轮二段[coordinator 轮外段插进链中/晚到
      // chain 段]）头字段取段首事件自身——turnStats 全局聚合的时间/跨度跨着别人
      // 的回合，会把段 1 的时刻显示在段 2 头上；同轮二段的墙钟跨度也只在首段头
      // 呈现（一轮一个总耗时）
      const segLocal = special != null || secondSeg;
      const headAt = segLocal ? ev.created_at : st.createdAt;
      const d = localDate(headAt);
      const dateLabel = d && d !== prevDate ? d : null;
      if (d) prevDate = d;
      currentHeader = {
        type: "turn-header",
        // key 带段首事件 seq 后缀：交错段同 turn_key 多个头，行 key 必须全局唯一
        key: `th-${tk}@${ev.seq}`,
        turnKey: tk,
        turnId: ev.turn_id,
        turnIndex: idx,
        special,
        seq: segLocal ? ev.seq : st.firstSeq,
        createdAt: headAt,
        collapsed: opts.collapsedTurns.has(tk),
        matchCount: 0,
        roundCount: st.roundIds.size,
        toolCount: st.toolCount,
        errorCount: st.errorCount,
        turnMs: segLocal
          ? null
          : Number.isFinite(st.firstAtMs) && Number.isFinite(st.lastAtMs)
            ? Math.max(0, st.lastAtMs - st.firstAtMs)
            : null,
        dateLabel,
        ended: st.ended,
        router: st.router,
        legacyChannelHistory: st.legacyChannelHistory,
        context: st.context,
        breakdown: st.breakdown,
      };
      rows.push(currentHeader);
    }

    // 类型筛选在 summarize 之前跳过（省隐藏类的摘要构造）；无键 = 折进头/镜像 kind，
    // 与 summarizeEvent 的 null 分支同集（结构测试锁两边同步）。turn 头统计在预扫
    // 已覆盖全部事件，不受筛选影响——骨架信息不丢失。
    const fk = EV_KIND_TO_FILTER[ev.kind];
    if (fk === undefined || opts.hiddenKinds.has(fk)) continue;
    const s = summarizeEvent(ev);
    if (!s) continue; // 折进头/镜像 kind 不生成行
    if (ev.kind === "assistant_message" && lastIndexOf.get(`${tk}|${ev.message_id ?? `__seq${ev.seq}`}`) !== i) {
      continue; // supersede：已被续写覆盖
    }

    // M2：仅搜索态构造 searchText（WeakMap 缓存，见 searchTextCache 注释）
    let match = true;
    if (q !== "") {
      let st = searchTextCache.get(ev);
      if (st === undefined) {
        st = `${s.summary}\n${JSON.stringify(ev.payload)}`.toLowerCase();
        searchTextCache.set(ev, st);
      }
      match = st.includes(q);
    }
    pendingRows.push({
      type: "event",
      key: `${tk}-${ev.kind}-${ev.seq}`,
      turnKey: tk,
      seq: ev.seq,
      createdAt: ev.created_at,
      t: Date.parse(ev.created_at) || null,
      kind: s.kind,
      label: ROW_KIND_LABELS[s.kind],
      summary: s.summary,
      isError: s.isError,
      thinkingDerived: s.thinkingDerived,
      isThinking: s.isThinking,
      isContinuation: s.isContinuation,
      durationMs: s.durationMs,
      tokens: s.tokens,
      match,
      event: ev,
    });
  }
  flushTurn();

  return rows;
}

// =========================================================================
// composable：尾部优先分页拉取
// =========================================================================

/** 每页事件数（大会话数据层：先载最新一页，「加载更早」向前翻） */
const TRAJECTORY_PAGE_SIZE = 1000;

/**
 * 轨迹回放视图 composable：尾部优先分页拉事件，暴露响应式状态。
 * 行模型由视图层 computed(buildRows) 派生（折叠/搜索/辅助开关是纯视图状态）。
 */
export function useTrajectory() {
  const events = ref<SessionEvent[]>([]);
  const loading = ref(false);
  /** 事件纪元前的旧会话（零事件，Phase 2A legacy 路由）→ UI 空态提示，非 bug */
  const legacy = ref(false);
  /** 窗口前（更早分页一侧）的全局轮次数（M3：轮号全局偏移；0 = 窗口从头开始） */
  const turnOffset = ref(0);

  let currentId: string | null = null;
  // 「加载更早」三件套 + 游标/错误，见 earlierPagination.ts——与 useProjectTrajectory
  // 同款收敛；onPage 钩子 = 窗口起点前移后重查全局轮偏移（M3）。
  const pagination = createEarlierPagination<SessionEvent>({
    currentId: () => currentId,
    pageSize: TRAJECTORY_PAGE_SIZE,
    fetch: (id, beforeSeq) => bridge.trajectory.listEvents(id, TRAJECTORY_PAGE_SIZE, beforeSeq),
    cursorOf: (e) => e.seq,
    onPage: () => void refreshTurnOffset(),
  });

  /** 窗口还有更早内容时查一次全局轮偏移（含孤儿桶一组；轮外段 cross: 与无
   *  turn_id 的 channel_coordinator 两端一致不计数，chain:/election: 归父后父
   *  id 自身已计数——见 repo::count_turns_before 注释；口径 = DISTINCT
   *  turn_id，与 buildRows 同源）。 */
  async function refreshTurnOffset() {
    const id = currentId;
    const minSeq = pagination.minCursor.value;
    if (!id || minSeq == null) return;
    try {
      const n = await bridge.trajectory.turnOffset(id, minSeq);
      if (currentId === id) turnOffset.value = n;
    } catch {
      /* 偏移查询失败降级为窗口相对编号（0），不阻断主流程 */
    }
  }

  async function load(conversationId: string) {
    currentId = conversationId;
    loading.value = true;
    pagination.error.value = null;
    try {
      const page = await bridge.trajectory.listEvents(conversationId, TRAJECTORY_PAGE_SIZE);
      if (currentId !== conversationId) return; // 切换会话竞态守卫
      legacy.value = page.length === 0;
      events.value = page;
      pagination.markFirstPage(page);
      turnOffset.value = 0;
      if (pagination.hasMore.value) void refreshTurnOffset();
    } catch (e) {
      if (currentId !== conversationId) return;
      pagination.error.value = e instanceof Error ? e.message : String(e);
      events.value = [];
      legacy.value = false;
      pagination.hasMore.value = false;
    } finally {
      if (currentId === conversationId) loading.value = false;
    }
  }

  /**
   * live 追加：拉取 seq > 已载最大 seq 的增量并原地拼接。
   * 返回新事件数（0 = 已追平）。调用方按需滚底（跟随纪律：仅在底部时跟随）。
   * append-only 保证新事件恒在尾部——supersede 的 assistant_message 会以新 seq
   * 重复出现，由 buildRows 的 lastIndexOf 归并，无需在此去重。
   */
  async function refreshLatest(): Promise<number> {
    const id = currentId;
    if (!id || loading.value) return 0;
    const maxSeq = events.value.length ? events.value[events.value.length - 1].seq : 0;
    try {
      const inc = await bridge.trajectory.listEvents(id, TRAJECTORY_PAGE_SIZE, undefined, maxSeq);
      if (currentId !== id) return 0; // 切换会话竞态守卫
      if (inc.length) {
        // 并发防御：push 通知（session:event-appended）与兜底轮询/发送起始轮询
        // 可能并发进入本函数，两边都从同一 maxSeq 起拉 → 同批增量被拼接两次
        // （重复行 + 重复 v-for key，全量 load 后才消失）。拼接时以**当前**
        // 尾部 seq 再过滤一次——后落者自动清零，竞态窗口就地关闭。
        const tail = events.value.length ? events.value[events.value.length - 1].seq : 0;
        const fresh = inc.filter((e) => e.seq > tail);
        if (fresh.length) {
          events.value = [...events.value, ...fresh];
          legacy.value = false;
        }
        return fresh.length;
      }
      return 0;
    } catch {
      return 0; // 轮询失败静默：下一轮再试（与影子日志同款宽容）
    }
  }

  /** 「加载更早」：以当前已载最小 seq 为游标向前翻一页（逻辑在 earlierPagination） */
  const loadEarlier = () => pagination.loadEarlier(events);

  return {
    events, loading,
    loadingEarlier: pagination.loadingEarlier,
    error: pagination.error,
    legacy,
    hasMore: pagination.hasMore,
    turnOffset,
    load,
    loadEarlier,
    refreshLatest,
  };
}
