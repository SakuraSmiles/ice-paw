// 聊天状态管理（会话列表 + 当前会话 + 消息 + 流式生成状态机）
// 侧栏不再按 Agent 过滤，显示全部会话混合列表
//
// ## 职责边界
// 本 store 只管「状态 + 动作」：会话 CRUD、消息分页、流式生成状态机
// （sending/streamingText/thinking/bgStreams/timeout）+ freezeCurrentAssistant 等。
// Tauri 事件监听（chat:* → 状态变更）已抽到 composables/useChatEvents.ts，
// 由 App.vue 在挂载时注册、卸载时拆卸；本 store 暴露事件层所需的状态 Map
// （bgStreams/pendingAuthRequests/pendingProposals/lastErrors）与动作
// （resetSendTimeout/clearSendTimeout/freezeCurrentAssistant）供其调用。
import { defineStore } from "pinia";
import { ref, computed } from "vue";
import { parseDbTime } from "../utils/time";
import { formatThinkingMs } from "../utils/format";
import type { Conversation, Message, ContentBlock } from "../types";
import { msgOf, stripInvokePrefix } from "../utils/errors";
import type {
  AuthScope,
  DelegationGrant,
  PendingAuthEntry,
  PendingAskEntry,
  ConfigProposalPayload,
  ConfigProposalResponse,
  ChatBudgetPayload,
  ChatModelSwitchedPayload,
  ChannelView,
} from "../types";
import { bridge } from "../api/bridge";
import { useAgentStore } from "./agent";
import {
  initialPhase as initialPhaseOf,
  nextPhase,
  type PhaseState,
  type PhaseEventName,
  type PhaseEventPayload,
} from "../utils/phaseMachine";
import { useProjectStore } from "./project";

/** 授权等待上限，与后端 tool_executor::wait_for_auth_response 的 TIMEOUT 对齐
 *  （120s 到点后端自动取消并发 tool-auth-request-cancel 清条目）*/
export const TOOL_AUTH_TIMEOUT_MS = 120_000;

/** @ 引用条目（输入框 chip；发送时映射为 ContentBlock reference 块） */
interface PendingRef {
  refKind: "conversation" | "agent" | "message";
  targetId: string;
  /** 展示名（`名称#短码`；短码由 utils/refs.ts shortCode 生成，纯装饰） */
  display: string;
}

export const useChatStore = defineStore("chat", () => {
  // ===== 会话列表（全部会话，不限 agent） =====
  const conversations = ref<Conversation[]>([]);
  const convLoading = ref(false);
  // 会话列表加载失败（页级数据源失败，UI-3 批：空白列表不再静默——错误态 + 重试）
  const convLoadError = ref<string | null>(null);

  async function loadConversations() {
    convLoading.value = true;
    try {
      const fresh = await bridge.conversations.listAll();
      // 撤销窗口（5s）内的行不回灌：乐观删除后延迟才真删后端，期间任何后台
      // 刷新（如 delegation-started）都会把「已删」会话带回列表——用户所见
      // 即「删除按钮不生效」。撤销走 undoDeleteConversation 独立恢复。
      const hidden = new Set(pendingDelete.value.keys());
      conversations.value = hidden.size > 0
        ? fresh.filter((c) => !hidden.has(c.id))
        : fresh;
      convLoadError.value = null;
    } catch (e) {
      console.error("加载会话列表失败:", e);
      convLoadError.value = e instanceof Error ? e.message : String(e);
    } finally {
      convLoading.value = false;
    }
  }

  // ===== 当前会话 =====
  const activeConvId = ref<string | null>(null);

  const activeConversation = computed(() =>
    conversations.value.find((c) => c.id === activeConvId.value) ?? null,
  );

  /** 侧栏高亮目标 id（导航一致性）：委派子会话在侧栏不可见（isUserChat 过滤），
   *  选中委派子会话时高亮应落到父会话（parent_conversation_id，深度=1 保证父为
   *  chat 会话）；其余会话高亮即自身。 */
  const highlightConvId = computed(() => {
    const c = activeConversation.value;
    if (c?.kind === "delegation" && c.parent_conversation_id) {
      return c.parent_conversation_id;
    }
    return activeConvId.value;
  });

  // ===== 委派卡按 tool_use 绑定子会话（MA-1 修正） =====
  // delegation-started 事件到达时登记：tool_use_id → child_conv_id。同轮多卡
  // 并行委派时，每张 running 卡的「打开任务」按自己的 tool_use id 查表精确跳转
  //（旧行为回退「会话级唯一 streaming 子会话」会把所有卡都跳到同一张）。
  // tool_use id 全局唯一，无需随会话切换清理；量级 = 委派次数，session 内存可承受。
  const delegationChildByToolUse = ref<Map<string, string>>(new Map());
  function bindDelegationChild(toolUseId: string, childConvId: string) {
    delegationChildByToolUse.value.set(toolUseId, childConvId);
  }

  /** 流式态复位（轮末/会话切换共用的单一切入点）——重置激活桶的轮字段。
   *  防逐字段漂移：曾因切换的 bg 恢复分支漏清 streamingToolCalls，把上一会话的
   *  工具调用（父会话的 delegate_to_agent）泄漏进新会话的 live 气泡底部渲染。
   *  注意：thinkingDuration / lastThinkingContent 不在此清——轮末要保留供展开查看，
   *  由会话切换处显式清。可传 convId 定向复位（事件层后台会话收尾用；
   *  缺省 = 激活会话桶）。*/
  function resetRoundStreaming(convId?: string) {
    const s = convId ? streamOf(convId) : streamOf(activeConvId.value ?? "");
    if (!s) return;
    s.streamingText = "";
    s.streamingThinking = "";
    s.streamingToolCalls = new Map();
    s.thinkingStartTime = null;
    // 摘要压缩进行中信号（chat:summary-started 置位）同生命周期复位——摘要发生在
    // Pipeline 起点、先于首轮流式，故随流式态一起清，防失败路径（无 summary-injected
    // 收尾）残留到下一回合。见 useChatEvents 的 summary-started/injected 订阅。
    s.summarizing = false;
  }

  /** 回合终结统一收尾：清回合锚点（turnFirstIdx 令 streaming 视图折叠沉淀；
   *  sendingConvId 令超时确认通道失效）。chat:done / chat:error / 停止时调用。
   *  可传 convId 定向（事件层后台 done/error 用；缺省 = 激活会话桶）。*/
  function clearTurnAnchors(convId?: string) {
    const s = convId ? streamOf(convId) : streamOf(activeConvId.value ?? "");
    if (!s) return;
    s.sendingConvId = null;
    s.turnFirstIdx = null;
  }

  /** 把项目 scope 同步到目标会话所属项目（散落 = null）。目标会话不在缓存时
   *  不动（返回 false 供调用方决定是否稍后补同步）。 */
  function syncProjectScope(id: string): boolean {
    const target = conversations.value.find((c) => c.id === id);
    if (!target) return false;
    useProjectStore().setActiveProject(target.project_id ?? null);
    return true;
  }

  function selectConversation(id: string, keepScope = false) {
    activeConvId.value = id;
    // 导航一致性（按意图分流，2026-09-20 第一性原理定稿）：默认（跨空间跳转
    // ——轨迹/委派回父/@ 引用/来件卡）同步 scope 到会话归属（侧栏跟随防错位）；
    // keepScope=true（空间内导航——侧栏列表点行、启动恢复、切空间自动选中、
    // 任务会话打开）不覆写——列表本身已是 scope 过滤的产物，点行是空间内操作，
    // 用户显式选择的 scope 优先于数据推导。目标会话尚不在缓存时跳过（委派
    // 子会话后台新建）——由 openConversationAtTrajectory 在刷新会话列表后补
    // 一次同步。
    if (!keepScope) syncProjectScope(id);
    // 2026-10-26 分桶：流式数据常驻各自桶（streams Map），切会话零搬运零恢复
    // ——旧 bgStreams 快照机制（只搬 text/thinking、工具/多轮结构丢失）整体退役。
    // 轮级瞬态（thinkingDuration/lastThinkingContent 是回合级展示单值，非桶数据）
    // 仍按切换清空。
    thinkingDuration.value = null;
    lastThinkingContent.value = null;
    lastFinishReason.value = null;
    clearBudget();
    clearChannelQueuedNotice();
    loadMessages(id);
    // 频道会话：拉成员/统筹者视图（异步不阻塞消息加载；非频道内部自清空）
    void refreshChannelView();
  }

  // ===== 消息（含分页） =====
  const messages = ref<Message[]>([]);
  const msgLoading = ref(false);
  const hasMore = ref(true);
  const loadingMore = ref(false);
  // 回合制分页游标（服务端权威锚 rowid，loadMoreMessages 唯一取用点）。
  // 不从 messages[0] 派生：乐观行 rowid:0 / 本地冻结行永不是锚。
  const pageCursor = ref<number | null>(null);
  // 是否真发生过向上翻页（「已显示全部消息」终注条件——比旧行数推断准）。
  const pagedOnce = ref(false);
  // 分页请求纪元：loadMessages 每次递增，令在途的 loadMore 失效。
  // 治 A→B→A 往返（R2 残余）：loadMessages 会把 loadingMore 复位，旧 A 分页响应
  // 在往返后 convId 又等于 A、被 convId 守卫放行——epoch 守卫补上这道闸，
  // 丢弃跨「重载」的陈旧分页（其游标已与重载后的首屏脱节，前插会重复/错位）。
  const msgEpoch = ref(0);
  // 消息首屏加载失败（页级数据源失败，UI-3 批：空白消息区不再静默——错误态 + 重试）。
  // retry 闭包捕获 convId，重试只针对发起时那个会话（切换后由新 loadMessages 覆盖）。
  const msgLoadError = ref<{ msg: string; retry: () => void } | null>(null);
  // 翻页加载失败（inline 提示，附重试——正文已在场，只欠更早一页）
  const loadMoreError = ref<string | null>(null);

  async function loadMessages(convId: string) {
    msgLoading.value = true;
    // 立即清空旧消息：loadMessages 是 async，await 期间 messages 仍持有上一会话内容，
    // 会导致切换瞬间在新会话标题下闪烁旧消息。先清空再加载。
    messages.value = [];
    hasMore.value = true;
    loadingMore.value = false;
    pageCursor.value = null;
    pagedOnce.value = false;
    msgEpoch.value += 1;
    const epoch = msgEpoch.value;
    msgLoadError.value = null;
    loadMoreError.value = null;
    try {
      const page = await bridge.messages.listByTurns(convId);
      // 竞态守卫（useProjectTrajectory 的 currentId !== pid 同款）：await 期间用户
      // 可能已切到别的会话——A→B 快速切换时 A 的晚到响应会整替 B 的 messages、
      // 同步污染 hasMore/游标。过期响应直接丢弃。
      if (convId !== activeConvId.value || epoch !== msgEpoch.value) return;
      // 防御形状：mock/旧返回无 rows 字段时回落空页（hasMore=false 与旧行为一致）
      const rows = Array.isArray(page?.rows) ? page.rows : [];
      messages.value = rows;
      pruneQueuedSteers(); // Steer「排队中」角标剪枝（每回合 assistant 出现摘最旧命中一条，FIFO 接手对齐）
      hasMore.value = page?.has_more === true;
      pageCursor.value = page?.next_before_anchor_rowid ?? null;
      // 切回正在流式的会话时流式正文由 ChatMessages 的 itemText 直读激活桶，无需再
      // 把 streamingText 同步进 messages 末条（旧同步整替数组元素会触发 O(N) 重算）。
    } catch (e) {
      console.error("加载消息列表失败:", e);
      // 只对仍激活的会话表态：过期会话的失败无界面承载（activeConvId 已易主）
      if (convId === activeConvId.value && epoch === msgEpoch.value) {
        msgLoadError.value = {
          msg: e instanceof Error ? e.message : String(e),
          retry: () => loadMessages(convId),
        };
      }
    } finally {
      // 只有仍是激活会话的加载才复位加载态：过期请求清 flag 会把新会话的
      // 「加载中」提前翻成完成（ChatMessages 的滚动恢复 watcher 盯 msgLoading 边沿）。
      if (convId === activeConvId.value && epoch === msgEpoch.value) msgLoading.value = false;
    }
  }

  async function loadMoreMessages() {
    // pageCursor 空 = 服务端矛盾态防御（hasMore=true 而游标缺席）早退
    if (loadingMore.value || !hasMore.value || messages.value.length === 0) return;
    if (pageCursor.value == null) return;
    if (!activeConvId.value) return;
    loadingMore.value = true;
    // 发起时记下会话 + 纪元：await 期间切走的话，旧会话的 older 消息不得前插进
    // 新会话列表；A→B→A 往返时 convId 守卫失效（往返后 convId 又等于 A），
    // epoch 守卫补闸——跨重载的陈旧分页直接丢弃。
    const convId = activeConvId.value;
    const cursor = pageCursor.value;
    const epoch = msgEpoch.value;
    try {
      const page = await bridge.messages.listByTurns(convId, { beforeAnchorRowid: cursor });
      // 竞态守卫：切会话瞬间返回的旧会话分页直接丢弃（前插必须在守卫之后）
      if (convId !== activeConvId.value) return;
      // 跨重载守卫：loadMessages 已把 messages/游标换成新首屏，旧分页的游标
      // 与之脱节，前插会重复或错位——整段丢弃。
      if (epoch !== msgEpoch.value) return;
      const older = Array.isArray(page?.rows) ? page.rows : [];
      hasMore.value = page?.has_more === true;
      pageCursor.value = page?.next_before_anchor_rowid ?? null;
      messages.value = [...older, ...messages.value];
      // 前插平移回合锚（批次 Z 修复）：turnFirstIdx 是回合起跑时的下标，前插 K 页
      // 后 messages 头部插入 older.length 条 → 不平移则生成中深跳（TurnRail/
      // @引用跳转补拉翻页）会把被前插的历史消息全部误判进 streaming 视图
      // （isTurnStreaming/groupInLiveTurn 以 idx >= turnFirstIdx 判定）。
      const s = streamOf(convId);
      if (s && s.turnFirstIdx !== null) s.turnFirstIdx += older.length;
      pagedOnce.value = true;
      loadMoreError.value = null;
    } catch (e) {
      console.error("加载更早消息失败:", e);
      // 只对仍激活会话表态（正文已在场，inline 提示即可，不挡正文）
      if (convId === activeConvId.value && epoch === msgEpoch.value) {
        loadMoreError.value = e instanceof Error ? e.message : String(e);
      }
    } finally {
      // 过期请求不清 loadingMore：清了会放行新会话的重复 loadMore（双拉双前插）。
      // 跨重载同理（loadMessages 已复位 loadingMore，此处不再动它）。
      if (convId === activeConvId.value && epoch === msgEpoch.value) loadingMore.value = false;
    }
  }

  // ===== 输入框草稿（跨页面切换保持） =====
  const draftText = ref("");

  // ===== 图片附件列表 =====
  const pendingImages = ref<{ data: string; mediaType: string; name: string }[]>([]);

  // ===== office/pdf 文件附件列表 =====
  // 与图片不同：文件在后端 send_message 入口 materialize 为 Text 块（doc::try_extract），
  // 不进 ContentBlock（LLM 读不了 OOXML 二进制）。前端只持有 base64 + 文件名 + 字节数（用于展示）。
  const pendingFiles = ref<{ name: string; data: string; size: number }[]>([]);

  // ===== @ 引用列表（会话 / agent / 消息）=====
  // Reference 块纯 UI 卡（后端 send 时 materialize 为快照 Text 给 LLM）。
  // 与 pendingImages 同生命周期：sendMessage 并块后清空。
  const pendingRefs = ref<PendingRef[]>([]);

  interface ConfigBlockedDraft {
    epoch: number;
    conversationEpoch: number;
    text: string;
    images: typeof pendingImages.value;
    files: typeof pendingFiles.value;
    refs: PendingRef[];
  }
  // 配置拦截发生在消息落库前；按会话保留完整输入，文件原字节不能只靠消息块恢复。
  const configBlockedDrafts = ref(new Map<string, ConfigBlockedDraft[]>());
  let configDraftEpoch = 0;
  const configDraftConversationEpochs = new Map<string, number>();
  const configBlockedDraftCount = computed(() =>
    activeConvId.value ? configBlockedDrafts.value.get(activeConvId.value)?.length ?? 0 : 0,
  );
  const canRestoreConfigDraft = computed(() =>
    configBlockedDraftCount.value > 0 && !sending.value && !draftText.value
    && !pendingImages.value.length && !pendingFiles.value.length && !pendingRefs.value.length,
  );
  function restoreConfigDraft(): boolean {
    const cid = activeConvId.value;
    if (!cid || !canRestoreConfigDraft.value) return false;
    const queue = configBlockedDrafts.value.get(cid)!;
    const saved = queue[0];
    draftText.value = saved.text;
    pendingImages.value = saved.images;
    pendingFiles.value = saved.files;
    pendingRefs.value = saved.refs;
    if (queue.length === 1) configBlockedDrafts.value.delete(cid);
    else configBlockedDrafts.value.set(cid, queue.slice(1));
    return true;
  }
  function captureConfigDraft(cid: string, text: string, blocks: ContentBlock[]): ConfigBlockedDraft {
    const images = pendingImages.value.map((image) => ({ ...image }));
    const refs = pendingRefs.value.map((entry) => ({ ...entry }));
    for (const block of blocks) {
      if (block.type === "image") images.push({ data: block.data, mediaType: block.media_type, name: "图片" });
      if (block.type === "reference") refs.push({ refKind: block.ref_kind, targetId: block.target_id, display: block.display });
    }
    return {
      epoch: configDraftEpoch, conversationEpoch: configDraftConversationEpochs.get(cid) ?? 0,
      text, images, files: pendingFiles.value.map((file) => ({ ...file })), refs,
    };
  }
  function recordConfigFailure(cid: string, error: unknown, saved: ConfigBlockedDraft): boolean {
    const message = stripInvokePrefix(msgOf(error)).replace(/^参数校验失败:\s*/, "");
    if (!message.startsWith("Agent 配置加载失败：")) return false;
    // 删除成功或整体重置后，迟到的 IPC 拒绝不能重新挂回已清理的草稿与错误。
    if (saved.epoch !== configDraftEpoch
      || saved.conversationEpoch !== (configDraftConversationEpochs.get(cid) ?? 0)) return true;
    configBlockedDrafts.value.set(cid, [...(configBlockedDrafts.value.get(cid) ?? []), saved]);
    setConvError(cid, `${message} 本条消息尚未发送，文字与附件已保留，可在输入区恢复。`, "agent.config");
    return true;
  }

  /** 加入引用 chip；同 kind+target 已存在则不加（返回 false，调用方闪已有 chip 反馈）。*/
  function addPendingRef(ref: PendingRef): boolean {
    if (pendingRefs.value.some((r) => r.refKind === ref.refKind && r.targetId === ref.targetId)) {
      return false;
    }
    pendingRefs.value.push(ref);
    return true;
  }

  // ===== 流式发送（2026-10-26 会话分桶：streams Map 为真相源，全局字段为激活桶投影） =====
  interface ToolCallState {
    id: string;
    name: string;
    arguments: string;
    ended: boolean;
    result?: { content: string; isError: boolean; durationMs: number; images?: { data: string; media_type: string }[] } | null;
  }
  /** 单会话的流式运行时状态（bgStreams 快照的全字段超集——切会话零搬运，
   *  数据常驻各自桶；全局字段（sending/streamingText/…）是激活桶的 computed
   *  投影，组件读点零改动）。 */
  interface SessionStream {
    sending: boolean;
    /** Router 调度没有模型占位；不能将末条历史 assistant 当成流式消息。 */
    routerActive: boolean;
    streamingText: string;
    streamingThinking: string;
    streamingToolCalls: Map<string, ToolCallState>;
    summarizing: boolean;
    thinkingStartTime: number | null;
    sendingConvId: string | null;
    turnFirstIdx: number | null;
    /** 相位状态机（批 2）：事件驱动权威相位 + 进入时间戳 + 上下文。 */
    phase: PhaseState;
    /** 进程感（chat:round-state 驱动，批 2）：当前轮号 / 回合累计时长。 */
    round: number;
    elapsedMs: number;
    /** 换档诚实化（2026-11-04）：本回合当前实际档位（null = 主档）。
     *  chat:model-switched 置位 / recovered 清空；回合结束与新回合清空。
     *  头部模型位、cursor-bar 换档胶囊的常驻数据源（状态上屏——治「换档了
     *  页面还显示主模型」的诚实性问题）。 */
    switchedTo: { alias: string; model: string; reason: string } | null;
  }
  function newStream(): SessionStream {
    return {
      sending: false,
      routerActive: false,
      streamingText: "",
      streamingThinking: "",
      streamingToolCalls: new Map(),
      summarizing: false,
      thinkingStartTime: null,
      sendingConvId: null,
      turnFirstIdx: null,
      phase: initialPhaseOf(),
      round: 0,
      elapsedMs: 0,
      switchedTo: null,
    };
  }
  /** 相位推进（桶内，事件层调用）：聚合桶内工具统计喂 reducer。 */
  function advancePhase(convId: string, event: PhaseEventName, payload: PhaseEventPayload) {
    const s = ensureStream(convId);
    let openCount = 0;
    let waitingCount = 0;
    let lastName: string | undefined;
    for (const c of s.streamingToolCalls.values()) {
      if (!c.ended) openCount += 1;
      else if (!c.result) waitingCount += 1;
      lastName = c.name;
    }
    s.phase = nextPhase(
      s.phase, event, payload, { openCount, waitingCount, lastName },
    );
  }
  /** 任意会话的相位（侧栏 badge 用；无桶 = 非在途，返回 null）。 */
  function phaseOfConv(convId: string) {
    const s = streamOf(convId);
    return s && s.sending ? s.phase : null;
  }
  /** 会话流式桶真相源。性能纪律（承 bgStreams 原约束）：事件层写桶字段用
   *  原地 mutate，勿整替 Map——streamingConvIds 的 keys 迭代依赖只在 Map 结构
   *  变化时失效（Sidebar/TaskPanel/TaskLedger 40ms tick 重算约束）。 */
  const streams = ref<Map<string, SessionStream>>(new Map());
  /** 取或建该会话的流式桶（写入口；返回 reactive 桶可直改字段）。
   *  ⚠️ 建桶分支必须 re-get 返回代理（2026-10-26 CI 时序敏感根治）：Vue 的
   *  reactive Map 只在 get 时包代理、set 存裸 target——直接返回 s 时调用方
   *  在裸引用上 mutate 不经 proxy set trap（零依赖触发），「建桶后的首次写
   *  是否可见」取决于读写的相对时序（本地快机碰巧对、CI 慢机暴露——
   *  ChatMessages.tool-collapse 沉淀用例 CI 独挂的真根因，当时双 nextTick
   *  只是绕开竞态未治本）。 */
  function ensureStream(convId: string): SessionStream {
    let s = streams.value.get(convId);
    if (!s) {
      s = newStream();
      streams.value.set(convId, s);
      return streams.value.get(convId)!; // 代理而非裸 target
    }
    return s;
  }
  /** 读任意会话的桶（无则 undefined，不建）。 */
  function streamOf(convId: string): SessionStream | undefined {
    return streams.value.get(convId);
  }
  /** 激活会话的桶投影（无激活会话或无桶 → 只读空视图）。 */
  const activeStream = computed<SessionStream>(() =>
    activeConvId.value ? streamOf(activeConvId.value) ?? EMPTY_STREAM : EMPTY_STREAM,
  );
  // 空视图（无激活会话/无桶时投影的只读哨兵）：freeze 防误写——computed
  // 投影链下任何对其的字段赋值都是 bug（写进共享哨兵会污染所有空视图且
  // 不触发反应性），冻结后在 dev 直接抛错暴露。
  const EMPTY_STREAM: SessionStream = Object.freeze(newStream()) as unknown as SessionStream;

  // 全局字段 = 激活桶投影（组件读点零改动；写点收口到 ensureStream 桶操作）
  const sending = computed(() => activeStream.value.sending);
  const routerActive = computed(() => activeStream.value.routerActive);
  const streamingText = computed(() => activeStream.value.streamingText);
  const lastFinishReason = ref<string | null>(null);
  const currentModel = ref<string | null>(null);

  // ===== 会话级 token 预算（chat:budget 事件驱动；HUD） =====
  // 与 lastFinishReason 同为「激活会话的回合级单值」：一次 send 的累计状态，
  // 新回合（sendMessage）/切会话时重置。事件层（useChatEvents）按 convId 过滤
  // 后调用 updateBudget——后台会话的预算事件不触本会话 HUD。
  // 纯软护栏（2026-10-30）：预算触顶不续期不硬停，故无续期 toast，只有 HUD。
  const budget = ref<ChatBudgetPayload | null>(null);

  function updateBudget(p: ChatBudgetPayload) {
    budget.value = p;
  }

  function clearBudget() {
    budget.value = null;
    // 换档 toast 同生命周期（回合级瞬态通知）：切会话/新回合即清，不跨回合残留
    modelSwitchNotice.value = null;
    if (modelSwitchTimer) { clearTimeout(modelSwitchTimer); modelSwitchTimer = null; }
    // 回合轮数事实同生命周期（selectConversation/sendMessage/clearActiveConversation
    // 三点都汇聚到本函数，勿散清——与 lastFinishReason 重置点对齐）
    lastTurnRounds.value = null;
  }

  // ===== 降级换档 toast（chat:model-switched 事件驱动） =====
  // 回合级瞬态通知：5s 自动消失，事件层按 convId 过滤后调用
  const modelSwitchNotice = ref<string | null>(null);
  let modelSwitchTimer: ReturnType<typeof setTimeout> | null = null;

  /** 换档原因 slug → 中文（与后端 fallback_trigger 分类表对齐） */
  const SWITCH_REASON_LABELS: Record<string, string> = {
    quota: "额度耗尽",
    rate_limited: "限流重试耗尽",
    network: "端点不可达",
    recovered: "已恢复",
  };

  /** 换档诚实化（2026-11-04）：桶内常驻档位（switchedTo）+ 头部模型位随实际
   *  档位走（currentModel——headerModel 流式期读它）。后台会话同样写桶（切回
   *  会话时状态在场）；toast 只在激活会话弹。 */
  function updateModelSwitched(cid: string, p: ChatModelSwitchedPayload) {
    const bucket = ensureStream(cid);
    if (p.reason === "recovered") {
      // 主档回探成功切回：档位回主档
      bucket.switchedTo = null;
    } else {
      bucket.switchedTo = { alias: p.to_alias, model: p.to_model, reason: p.reason };
    }
    if (cid === activeConvId.value) currentModel.value = p.to_model;
    else return; // 后台会话：桶内照写，不弹激活会话的 toast
    if (p.reason === "recovered") {
      modelSwitchNotice.value =
        `已切回主模型：${p.to_alias || p.to_model}（${p.to_model}）`;
    } else {
      const reason = SWITCH_REASON_LABELS[p.reason] ?? p.reason;
      modelSwitchNotice.value =
        `模型已切换：${p.to_alias}（${p.to_model}）——主模型${reason}，继续生成`;
    }
    if (modelSwitchTimer) clearTimeout(modelSwitchTimer);
    modelSwitchTimer = setTimeout(() => {
      modelSwitchNotice.value = null;
      modelSwitchTimer = null;
    }, 5000);
  }

  // ===== 回合轮数事实（finish_reason=tool_use 提示行文案判据） =====
  // 回合级单值，随 clearBudget 重置。2026-10-30 纯软护栏后 tool_use 不再硬停触发，
  // 该字段仅供 finishReasonLabel 防御性分支使用。
  const lastTurnRounds = ref<number | null>(null);

  // ===== 流式工具调用/思考状态（投影；真身在激活桶） =====
  const streamingToolCalls = computed(() => activeStream.value.streamingToolCalls);
  const streamingThinking = computed(() => activeStream.value.streamingThinking);
  /** 换档诚实化：激活会话当前实际档位（null = 主档）——cursor-bar 胶囊数据源。 */
  const switchedTo = computed(() => activeStream.value.switchedTo);
  /** 摘要压缩进行中（chat:summary-started 置位 / summary-injected·首 token 复位）。
   *  0.9 阶段提示：气泡 footer「压缩历史消息中」的驱动信号。回合级瞬态，
   *  随 resetRoundStreaming 复位（防失败路径残留）。 */
  const summarizing = computed(() => activeStream.value.summarizing);
  const thinkingStartTime = computed(() => activeStream.value.thinkingStartTime);
  const thinkingDuration = ref<string | null>(null);
  /** 思考结束后保留内容，让用户仍可展开查看 */
  const lastThinkingContent = ref<string | null>(null);
  /** 按消息 ID 持久化思考耗时（切换会话不丢，刷新才丢） */
  const thinkingDurations = ref<Map<string, string>>(new Map());
  /** pendingAuthRequests: 按 convId 索引的待处理工具授权请求（#10 路由模型）。
   *  事件 handler 始终按 convId 存（同会话工具串行执行 → 每会话至多一条在等），
   *  值含 receivedAt 供 120s 倒计时渲染。渲染按用户注意力分流：
   *  - activeConvAuthRequest → 激活会话：输入框上方内联卡（AuthRequestCard）
   *  - backgroundAuthRequests → 其它会话：全局右下通知栈（AuthNoticeStack，
   *    带会话身份可跳转）——取代旧 ToolAuthDialog 的「全局单 modal」混淆源。*/
  const pendingAuthRequests = ref<Map<string, PendingAuthEntry>>(new Map());
  /** 激活会话的待处理授权（内联卡渲染；无全局兜底——后台会话走通知栈）*/
  const activeConvAuthRequest = computed<PendingAuthEntry | null>(() =>
    activeConvId.value ? pendingAuthRequests.value.get(activeConvId.value) ?? null : null,
  );
  /** 非激活会话的待处理授权（右下通知栈渲染），[convId, entry] 对*/
  const backgroundAuthRequests = computed<Array<[string, PendingAuthEntry]>>(() =>
    [...pendingAuthRequests.value.entries()].filter(([cid]) => cid !== activeConvId.value),
  );
  /** pendingProposals: 按 convId 索引的待处理配置提案。
   *  computed pendingProposal 暴露激活会话的条目（内联卡片随激活会话渲染）。*/
  const pendingProposals = ref<Map<string, ConfigProposalPayload>>(new Map());
  const pendingProposal = computed(() =>
    activeConvId.value ? pendingProposals.value.get(activeConvId.value) ?? null : null,
  );
  /** pendingAskRequests: 按 convId 索引的待处理用户选择（ask_user，2026-09-30）。
   *  同 #10 注意力路由：激活会话 → 输入框上方内联选择卡（AskUserCard）；
   *  非激活会话 → 右下通知栈（AuthNoticeStack 扩展渲染，可跳转/跳过）。
   *  常驻等待无倒计时；清条目 = 作答（invoke 乐观删）或后端 cancel 事件。*/
  const pendingAskRequests = ref<Map<string, PendingAskEntry>>(new Map());
  /** 激活会话的待处理选择（内联选择卡渲染） */
  const activeConvAskRequest = computed<PendingAskEntry | null>(() =>
    activeConvId.value ? pendingAskRequests.value.get(activeConvId.value) ?? null : null,
  );
  /** 非激活会话的待处理选择（右下通知栈渲染），[convId, entry] 对 */
  const backgroundAskRequests = computed<Array<[string, PendingAskEntry]>>(() =>
    [...pendingAskRequests.value.entries()].filter(([cid]) => cid !== activeConvId.value),
  );
  /** 每会话最近一次发送错误（chat:error 的用户可读消息 + 后端分类 kind）。
   *  按 conversation_id 隔离——A 会话的错误横幅不会串到 B 会话顶部。
   *  kind 是后端 error_mapping 单一真相源产的 slug（如 `llm.auth`），前端只做
   *  集合匹配挂行动按钮，不重复 substring 分类。
   *  （chat:error 仅在错误属于当前激活会话时才写入；切会话时 computed 自然取目标会话条目）*/
  const lastErrors = ref<Map<string, { message: string; kind: string; agentId?: string }>>(new Map());
  // 阻塞事实独立于可关闭的错误横幅；只有真正起跑或会话清理才能解除。
  const configBlockedConvs = ref(new Set<string>());
  const isConfigBlocked = computed(() =>
    activeConvId.value ? configBlockedConvs.value.has(activeConvId.value) : false,
  );
  function clearConfigBlocked(cid: string) {
    configBlockedConvs.value.delete(cid);
  }
  const lastError = computed(() =>
    activeConvId.value ? lastErrors.value.get(activeConvId.value)?.message ?? null : null,
  );
  const lastErrorKind = computed(() =>
    activeConvId.value ? lastErrors.value.get(activeConvId.value)?.kind ?? null : null,
  );
  const lastErrorAgentId = computed(() =>
    activeConvId.value ? lastErrors.value.get(activeConvId.value)?.agentId ?? null : null,
  );

  /** 最近一次失败发送的内容（UI-2 批次三：错误横幅「重试」的数据源）。
   *  sendMessage 成功进入流式前记录；失败后据此可一键重发同内容。
   *  会话隔离：只保留当前会话的（切会话即弃——旧会话的失败由用户自行去该会话处理）。*/
  const lastFailedSend = ref<{ content: string; blocks: import("../types").ContentBlock[] } | null>(null);

  /** 写入会话错误横幅（唯一入口，message 与 kind 成对出现不漂移）。*/
  function setConvError(cid: string, message: string, kind: string, agentId?: string) {
    if (kind === "agent.config") configBlockedConvs.value.add(cid);
    const m = new Map(lastErrors.value);
    m.set(cid, { message, kind, ...(agentId !== undefined ? { agentId } : {}) });
    lastErrors.value = m;
  }

  /** 关闭错误横幅（纯视觉 dismissing，不动任何消息）。*/
  function clearConvError() {
    if (!activeConvId.value) return;
    const m = new Map(lastErrors.value);
    m.delete(activeConvId.value);
    lastErrors.value = m;
  }
  let sendTimeout: ReturnType<typeof setTimeout> | null = null;

  /** 本次在途发送所属会话（桶字段投影——跨会话切换后仍指向发起回合的会话）。
   *  60s 静默超时确认时用它问后端「该会话还在跑吗」。 */
  const sendingConvId = computed<string | null>(() => activeStream.value.sendingConvId);

  /** 当前回合首条消息（用户消息）在 messages 中的下标——回合进行期间该下标之后
   *  的消息保持 MarkdownRenderer 的 streaming 视图（代码块不折叠），避免多轮工具
   *  回合每轮冻结时代码块「展开→瞬间折叠」造成列表高度骤缩、滚动条跳动。
   *  回合结束（chat:done / 出错 / 下次发送）失效，折叠在回合边界一次性沉淀。 */
  const turnFirstIdx = computed<number | null>(() => activeStream.value.turnFirstIdx);

  /** 重置 60s 静默超时（滑动窗口）：任何活动事件调用一次即重新计时。
   *
   *  超时触发时**不直接**翻转 sending——先向后端确认（is_conversation_streaming）。
   *  事件心跳靠逐点埋设、枚举永远不全（多图 OCR / 单个慢工具 / 慢 TTFT / 未来新增的
   *  重活都可能静默超 60s）；后端注册表才是唯一真相。确认仍在跑 → 重新计时；
   *  确认死了（或后端不可达）→ 翻转 sending（不清 streaming，交由后端
   *  chat:done(abort) 走 freeze）。误判「已完成」会放行第二条消息打进还在跑的
   *  回合，引发回复丢失/消息消失级联——宁可多等一轮也不误杀。*/
  function resetSendTimeout() {
    if (sendTimeout) clearTimeout(sendTimeout);
    sendTimeout = setTimeout(async () => {
      if (pendingAuthRequests.value.size > 0) { resetSendTimeout(); return; }
      // 2026-10-26 分桶：跨会话保护——遍历所有 sending 桶逐个向后端确认
      //（旧全局单锚只保护「发起回合」，桶架构下每个在途会话都该被收口；
      // 通常 ≤2 个在途，探测成本可忽略）
      const pending: string[] = [];
      for (const [cid, s] of streams.value) {
        if (s.sending) pending.push(cid);
      }
      if (pending.length === 0) return;
      for (const cid of pending) {
        let alive: boolean;
        try {
          alive = await bridge.chat.isStreaming(cid);
        } catch {
          alive = false; // 后端不可达（应用关闭中等）——按已死处理
        }
        // await 期间回合可能已正常完成（chat:done 已删桶）——不再动手
        const s = streamOf(cid);
        if (!s || !s.sending) continue;
        if (alive) continue; // 后端仍在跑：静默只是没有事件，继续等心跳
        console.warn(`静默超时（60s 无活动且后端确认 ${cid} 无在途任务），重置发送状态`);
        s.sending = false;
        s.routerActive = false;
        s.sendingConvId = null;
      }
      resetSendTimeout(); // 仍有在途桶则继续守
    }, 60000);
  }

  /** 清除静默超时定时器（完成 / 出错 / 停止 / 切会话时调用）。
   *  供 useChatEvents 与本 store 动作共用（sendTimeout 由本 store 独家持有）。*/
  function clearSendTimeout() {
    if (sendTimeout) { clearTimeout(sendTimeout); sendTimeout = null; }
  }

  /** 组装待发送内容：图片 → image 块、@ 引用 → reference 块、office/pdf 附件 →
   *  attachment 块 + files（消费 chips，返回后端 send 的 files 入参）。
   *  sendMessage 正常路径与频道在途插话分支共用——两路径都要消费已挂附件。
   *  office/pdf 附件由后端 materialize 为 attachment（UI 卡片，不进 LLM）+ text
   *  （提取正文，进 LLM）；前端乐观气泡只放元信息占位，后端为唯一真源
   *  （会剥离乐观块并从 files 重建，故不污染 query/标题——join_text 跳过 attachment）。*/
  function collectSendAttachments(blocks: import("../types").ContentBlock[]): import("../types").AttachedFile[] | undefined {
    if (pendingImages.value.length > 0) {
      for (const img of pendingImages.value) {
        blocks.push({ type: "image", data: img.data, media_type: img.mediaType });
      }
      pendingImages.value = [];
    }
    // @ 引用：Reference 块（纯 UI 卡）进 blocks；后端 send 时为每个 Reference
    // 紧随插入展开快照 Text（发 LLM）——Reference 本身保留落库渲染卡片。
    if (pendingRefs.value.length > 0) {
      for (const r of pendingRefs.value) {
        blocks.push({ type: "reference", ref_kind: r.refKind, target_id: r.targetId, display: r.display });
      }
      pendingRefs.value = [];
    }
    let files: import("../types").AttachedFile[] | undefined;
    if (pendingFiles.value.length > 0) {
      files = pendingFiles.value.map((f) => ({ name: f.name, data: f.data }));
      for (const f of pendingFiles.value) {
        const dot = f.name.lastIndexOf(".");
        const kind = dot >= 0 ? f.name.slice(dot + 1).toLowerCase() : "";
        blocks.push({ type: "attachment", name: f.name, kind, size: f.size });
      }
      pendingFiles.value = [];
    }
    return files;
  }

  // ===== 频道 v1（kind='channel' 会话的成员/统筹者档案 + 在途插话提示） =====
  const channelView = ref<ChannelView | null>(null);

  /** 刷新激活会话的频道视图（selectConversation / 治理动作后调用）。
   *  非频道会话直接清空。归档频道照常返回（头部只读展示用）。*/
  async function refreshChannelView() {
    const conv = activeConversation.value;
    if (!conv || conv.kind !== "channel" || !conv.project_id) {
      channelView.value = null;
      return;
    }
    const convId = conv.id;
    try {
      const view = await bridge.channels.get(conv.project_id);
      // await 归属守卫（批次 Z/B5 修复）：频道 A→B 快速切换时两条 IPC 无顺序
      // 保证，A 的晚到响应会覆盖 B 的名册/统筹者档案且无 watcher 自愈回正
      if (activeConvId.value === convId) channelView.value = view;
    } catch (e) {
      console.error("加载频道视图失败:", e);
    }
  }

  /** 频道在途插话轻提示（「当前回合结束后处理」）：插话发出即显示、5s 淡出
   *  （与 modelSwitchNotice 同款 timer 模式）——插话气泡本身经事件驱动刷新可见，
   *  提示只补「何时被处理」这一层信息。*/
  const channelQueuedNotice = ref(false);
  let channelQueuedTimer: ReturnType<typeof setTimeout> | null = null;
  function showChannelQueuedNotice() {
    channelQueuedNotice.value = true;
    if (channelQueuedTimer) clearTimeout(channelQueuedTimer);
    channelQueuedTimer = setTimeout(() => {
      channelQueuedNotice.value = false;
      channelQueuedTimer = null;
    }, 5000);
  }
  function clearChannelQueuedNotice() {
    channelQueuedNotice.value = false;
    if (channelQueuedTimer) { clearTimeout(channelQueuedTimer); channelQueuedTimer = null; }
  }

  // ===== Steer（1v1 生成中插话）「排队中」角标簿记 =====
  // 发送时后端返回 msgId（= 落库用户消息 id，turn_id == user_msg_id 不变式），
  // 登记进集合；loadMessages 权威落流后反向扫描剪枝——凡其后已出现 assistant
  // 消息（turn B 启动/应答，含占位行）即摘除。消息 id 全局唯一（UUID），
  // 跨会话不误匹配；未应答插话的角标跨切换保留（继续排队是真实状态）。
  const queuedSteerIds = ref<Set<string>>(new Set());

  // Steer 插话「预告一次 abort」：插话发送时置位（会话 id），chat:done 到达时消费。
  // 该 abort 是插话打断（非用户主动停止），呈现层静默衔接——设计稿 §11 transition
  // prompt deferred（「已手动停止」不该在插话打断时出现）。stop 返回 false 的兜底
  // 路径（会话已自然收尾、无 abort）由下一次正常 send 清 null 防残留。
  const steerAbortExpected = ref<string | null>(null);

  /** 剪枝「排队中」角标：反向扫描当前消息列表，queuedSteer 消息之后出现
   *  assistant 即视为已接手（turn B 启动）。一次只摘最旧命中一条（Steer P3 4.3：
   *  积压多条插话 FIFO 逐回合各自接手——后端 marker 记账一次消费一个锚点，
   *  一次全摘会把仍在排队的后续插话误标「已接手」；每回合收尾/新事件都会触发
   *  loadMessages，逐次收敛）。原地 mutate Set（同 bgStreams 模式）。*/
  function pruneQueuedSteers() {
    if (queuedSteerIds.value.size === 0) return;
    let hasAssistantAfter = false;
    let oldestHit: string | null = null;
    for (let i = messages.value.length - 1; i >= 0; i--) {
      const m = messages.value[i];
      if (m.role === "assistant") {
        hasAssistantAfter = true;
      } else if (m.role === "user" && queuedSteerIds.value.has(m.id)) {
        // 反向扫描依次命中由新到旧；扫完全程留在手上的即最旧命中，摘它一条
        if (hasAssistantAfter) oldestHit = m.id;
      }
    }
    if (oldestHit) queuedSteerIds.value.delete(oldestHit);
  }

  async function sendMessage(content: string, contentBlocks?: ContentBlock[], mentions?: string[], recoveryText = content) {
    if (!activeConvId.value) return;
    const configDraft = captureConfigDraft(activeConvId.value, recoveryText, contentBlocks ?? []);
    const isChannel = activeConversation.value?.kind === "channel";
    if (sending.value && !isChannel) {
      // Steer（1v1 生成中插话）：后端在会话在途时物化用户消息 + 打断在途回合，
      // turn_ended 后由 steer watcher 自动续跑新回合。配置预检通过后消息入账（DB
      // 积压为真相源），返回 msgId 供「排队中」角标定位。乐观插入即时可见（turn B 的
      // chat:start 会权威 loadMessages 整替，零重复）；不重置流式态、不动回合锚点
      //（它们仍归属在途回合 A，由其 chat:done 收尾）。
      const blocks = (contentBlocks ?? []).slice();
      const files = collectSendAttachments(blocks);
      const steerConvId = activeConvId.value;
      const steerModel = currentModel.value;
      // 预告一次 abort：后端 Steer 分支会 stop 在途回合 → chat:done(abort)。该 abort
      // 是插话打断而非用户手动停止，事件层据此静默（不显「已手动停止」）。
      steerAbortExpected.value = steerConvId;
      try {
        const msgId = await bridge.chat.sendMessage(
          steerConvId, content, blocks.length > 0 ? blocks : undefined, true, files, mentions,
        );
        queuedSteerIds.value.add(msgId);
        touchConversation(steerConvId); // id 键控的全局会话表操作，切走后照常执行
        // await 归属守卫（批次 Z/B5 修复）：invoke 在途切会话时乐观行不得前插进
        // 新会话列表（B5-2）
        if (steerConvId !== activeConvId.value) return;
        messages.value = [
          ...messages.value,
          {
            id: msgId,
            conversation_id: steerConvId,
            role: "user",
            content,
            content_blocks: blocks.length > 0 ? JSON.stringify(blocks) : "[]",
            token_count: null,
            error: null,
            created_at: new Date().toISOString(),
            rowid: 0,
            model: steerModel,
          },
        ];
      } catch (e) {
        console.error("1v1 插话发送失败:", e);
        const raw = e instanceof Error ? e.message : String(e);
        steerAbortExpected.value = null; // 发送失败无 abort，作废预告
        if (!recordConfigFailure(steerConvId, e, configDraft)) {
          lastFailedSend.value = { content, blocks }; // Steer P3 4.1：横幅「重试」钮以它为据（此前 steer 失败无重试出口）
          setConvError(steerConvId, `请求没有送达（${raw}）。这条消息未发出。`, "send_failed");
        }
      }
      return;
    }
    if (sending.value && isChannel) {
      // 频道在途插话（C8 发送不拦截）：后端 handle_user_send 物化无条件成功——
      // 消息照发，但不打扰在途回合（不重置流式态、不做乐观占位 push——插话
      // 落流事实经 user_message 事件驱动 loadMessages 权威刷新，本地占位会重复）。
      const blocks = (contentBlocks ?? []).slice();
      const files = collectSendAttachments(blocks);
      showChannelQueuedNotice();
      const queuedConvId = activeConvId.value;
      try {
        await bridge.chat.sendMessage(queuedConvId, content, blocks.length > 0 ? blocks : undefined, true, files, mentions);
        touchConversation(queuedConvId);
      } catch (e) {
        console.error("频道插话发送失败:", e);
        const raw = e instanceof Error ? e.message : String(e);
        if (!recordConfigFailure(queuedConvId, e, configDraft)) {
          lastFailedSend.value = { content, blocks }; // Steer P3 4.1：失败可见 + 重试出口
          setConvError(queuedConvId, `请求没有送达（${raw}）。这条消息未发出。`, "send_failed");
        }
      }
      return;
    }
    steerAbortExpected.value = null; // 正常回合开始，作废旧插话预告（防 stop-false 兜底残留）
    const roundStream = ensureStream(activeConvId.value);
    roundStream.sending = true;
    lastFailedSend.value = { content, blocks: contentBlocks ?? [] }; // 失败重发依据（chat:done 清）
    // 清掉当前会话的错误横幅（per-conv 隔离：只清本会话，不影响其它会话）
    if (activeConvId.value) {
      const m = new Map(lastErrors.value);
      m.delete(activeConvId.value);
      lastErrors.value = m;
    }
    resetRoundStreaming(); // 流式核心复位走单一切入点（text/thinking/toolCalls/thinkingStartTime）
    thinkingDuration.value = null;
    lastThinkingContent.value = null;
    lastFinishReason.value = null;
    clearBudget(); // 新回合新预算（后端 LoopBudget 是 per-send 的）

    // 从当前 Agent 获取模型名
    const agentStore = useAgentStore();
    const conv = activeConversation.value;
    const agent = conv ? agentStore.getById(conv.agent_id) : null;
    currentModel.value = agent?.model ?? null;
    // 新回合从主档起跑：清上一回合遗留的换档档位（防 sending 置位瞬间闪旧胶囊）
    ensureStream(activeConvId.value).switchedTo = null;

    const blocks = contentBlocks ?? [];
    const files = collectSendAttachments(blocks);

    const blocksJson = blocks.length > 0 ? JSON.stringify(blocks) : "[]";
    const userMsg: Message = {
      id: "user-" + Date.now(),
      conversation_id: activeConvId.value,
      role: "user",
      content,
      content_blocks: blocksJson,
      token_count: null,
      error: null,
      created_at: new Date().toISOString(),
      rowid: 0,
      model: currentModel.value,
    };
    messages.value = [...messages.value, userMsg];
    // 回合锚点：本轮所有消息的下标基线（streaming 视图判定 + 超时确认的会话归属）
    roundStream.turnFirstIdx = messages.value.length - 1;
    // 本回合会话的闭包快照：失败回滚一律以此为键（await 在途期间用户可能已切走，
    // activeConvId 会漂移；后续回合也可能占用桶——本地快照不漂移）
    const roundConvId = activeConvId.value;
    roundStream.sendingConvId = roundConvId;

    // 侧栏卡片：把该会话标记为「刚交互」（更新时间 + 置顶到列表上方）
    if (activeConvId.value) touchConversation(activeConvId.value);

    // 前端超时保护（滑动窗口）：60s 无任何活动事件才触发；活动事件 handler 会 reset
    resetSendTimeout();

    try {
      await bridge.chat.sendMessage(activeConvId.value, content, blocks.length > 0 ? blocks : undefined, true, files, mentions);
    } catch (e) {
      // 发送失败必须「看得见」：错误横幅（含重试）+ 回滚乐观用户消息。
      // 此前只 console.error——并发防御（后端拒绝同会话在途时的新 send）被触发时
      // 用户看到的是「发送没反应」，且乐观气泡从未落库、切走再切回就消失。
      console.error("发送消息失败:", e);
      const raw = e instanceof Error ? e.message : String(e);
      const detail = raw.includes("在途生成任务")
        ? "上一条消息仍在处理中，这条没有发出。等上一条完成或先停止生成，再点重试。"
        : `请求没有送达（${raw}）。这条消息未发出，可点重试。`;
      // 回滚与报错一律以发起回合的会话（roundConvId）为键，勿用失败时刻的
      // activeConvId：发送在途时切到 B，横幅会挂到 B 头上；bgStreams 的快照不清
      // 则切回 A 时恢复出无机制翻转的幽灵「生成中」（本 catch 已清超时保护），
      // 输入被锁死、只能手点停止。
      if (!recordConfigFailure(roundConvId, e, configDraft)) setConvError(roundConvId, detail, "send_failed");
      streams.value.delete(roundConvId);
      // 回滚乐观插入的用户气泡（后端已拒，这行从未落库，留着会在切回时凭空消失；
      // 已切走时 messages 是新会话列表，跳过整替避免无谓重渲）
      if (roundConvId === activeConvId.value) {
        messages.value = messages.value.filter((msg) => msg.id !== userMsg.id);
      }
      // 回合锚点仍归属本回合才收尾：在途期间用户可能在别的会话发起了新回合
      //（桶的 sendingConvId 已易主）——不得误杀新回合的 sending/超时保护。
      const rs = streamOf(roundConvId);
      if (rs && rs.sendingConvId === roundConvId) {
        rs.sending = false;
        clearTurnAnchors(roundConvId); // 回合终结统一收尾（sendingConvId + turnFirstIdx）
        clearSendTimeout();
        rs.streamingText = "";
      }
    }
  }

  async function stopGeneration() {
    const cid = activeConvId.value;
    if (!cid) return;
    clearSendTimeout();
    // 用户主动停止（Steer P3 4.2）：作废插话预告——预告在场会把本次手动停止的
    // abort done 误静默成「插话打断」（不显「已手动停止」）
    steerAbortExpected.value = null;
    // 乐观停止「生成中」状态（隐藏光标）。**不清空 streaming 内容**——交由后端
    // cancel → finalize_cancel emit 的 chat:done(abort) 走 freezeCurrentAssistant
    // 统一把已生成的部分冻结到末条 assistant。若这里先清空，chat:done 的 freeze
    // 会写入空内容，导致取消时输出到一半的气泡消失。
    const stopStream = ensureStream(cid);
    stopStream.sending = false;
    clearTurnAnchors(cid);
    try {
      await bridge.chat.stopGeneration(cid);
    } catch (e) {
      // 停止失败不再静默（U0-11）：先问后端真相——仍在生成则回滚乐观停止
      //（否则停止钮消失、sending=false 下新消息会被后端「在途生成」拒绝，
      // 用户以为停了实际没停）；确认已死则维持停止。turnFirstIdx 不重建
      //（流式折叠视图降级为普通追加，chat:done 冻结不依赖它）。
      let alive = false;
      try {
        alive = await bridge.chat.isStreaming(cid);
      } catch { /* 后端不可达——按已死处理（60s 超时确认同款语义） */ }
      if (alive) {
        stopStream.sending = true;
        stopStream.sendingConvId = cid;
        resetSendTimeout();
      }
      setConvError(
        cid,
        `停止生成失败（${e instanceof Error ? e.message : String(e)}）——` +
          (alive ? "回合仍在继续，可再点一次停止。" : "回合似乎已结束，稍候界面会自行恢复。"),
        "stop_failed",
      );
    }
  }

  /** 作答/授权响应的 in-flight 判重（同步段防双击双发——invoke-first 改造后
   *  接管原「乐观先删」的防抖职责；请求结束即移除，失败可重点）。*/
  const pendingResponds = new Set<string>();

  /** 发送授权响应（#11 带 scope 范围档；委派授权带 delegationGrant 预授权档）。
   *  按 request_id 定位——通知栈里的条目不属于激活会话，不能再走「当前条目」
   *  语义。invoke-first：成功才删（2026-10-08 P1——旧「先删后 invoke」在 invoke
   *  失败时卡已消失而后端没收到响应；授权有 120s 超时兜底但失败静默吞卡仍是
   *  坏体验）。失败保留卡可重试 + 横幅可见。*/
  async function respondToAuth(
    requestId: string,
    allowed: boolean,
    scope: AuthScope = "once",
    delegationGrant?: DelegationGrant,
  ) {
    if (pendingResponds.has(requestId)) return;
    pendingResponds.add(requestId);
    // invoke 直达后端（原 emit 通道因 Tauri v2 事件作用域不匹配而失效）
    try {
      await bridge.chat.respondAuth({
        request_id: requestId,
        allowed,
        scope,
        delegation_grant: delegationGrant,
      });
    } catch (e) {
      const raw = e instanceof Error ? e.message : String(e);
      const target = [...pendingAuthRequests.value.entries()]
        .find(([, v]) => v.payload.request_id === requestId)?.[0];
      if (target) {
        setConvError(target, `授权响应发送失败（${raw}），卡已保留，请重试。`, "respond_failed");
      }
      return;
    } finally {
      pendingResponds.delete(requestId);
    }
    const m = new Map(pendingAuthRequests.value);
    for (const [cid, entry] of m) {
      if (entry.payload.request_id === requestId) { m.delete(cid); break; }
    }
    pendingAuthRequests.value = m;
  }

  /** 发送配置提案响应回 Rust */
  async function respondToProposal(response: ConfigProposalResponse) {
    // invoke 直达后端（原 emit 通道因 Tauri v2 事件作用域不匹配而失效）
    await bridge.chat.respondProposal({
      request_id: response.request_id,
      decision: response.decision,
      reason: response.reason ?? null,
      changes: response.changes,
    });
    // 按 request_id 反查会话删条目（批次 Z/B5 修复：原在 await 之后才读
    // activeConvId——长批准链中用户切走会话时拿到的是新激活会话，旧会话的
    // 提案卡残留可二次点击（后端已消费）。镜像 respondToAuth 的反查形态）
    const m = new Map(pendingProposals.value);
    for (const [cid, entry] of m) {
      if (entry.request_id === response.request_id) { m.delete(cid); break; }
    }
    pendingProposals.value = m;
  }

  /** 发送用户选择（ask_user）作答回 Rust。按 request_id 定位（通知栈条目不属
   *  激活会话）。invoke-first：成功才删（2026-10-08 P1——旧「先删后 invoke」
   *  在 invoke 失败时卡已消失而后端没收到响应，ask_user 是常驻等待（拍板无
   *  超时）、唯一中止路径是用户停止生成——失败即回合挂死无重试出口）。
   *  dismissed = 用户主动跳过（agent 收到「自行决策并说明」）。*/
  async function respondToAsk(
    requestId: string,
    action: "answered" | "dismissed",
    selected: string[] = [],
    customText?: string | null,
  ) {
    if (pendingResponds.has(requestId)) return;
    pendingResponds.add(requestId);
    try {
      await bridge.chat.respondAsk({
        request_id: requestId,
        action,
        selected,
        custom_text: customText ?? null,
      });
    } catch (e) {
      const raw = e instanceof Error ? e.message : String(e);
      const target = [...pendingAskRequests.value.entries()]
        .find(([, v]) => v.payload.request_id === requestId)?.[0];
      if (target) {
        setConvError(
          target,
          `作答发送失败（${raw}），问题卡已保留，请重新作答。`,
          "respond_failed",
        );
      }
      return;
    } finally {
      pendingResponds.delete(requestId);
    }
    const m = new Map(pendingAskRequests.value);
    let answeredCid: string | null = null;
    for (const [cid, entry] of m) {
      if (entry.payload.request_id === requestId) { m.delete(cid); answeredCid = cid; break; }
    }
    pendingAskRequests.value = m;
    // 作答即推进相位（批次 Z 修复）：ask_user 无 responded 后端事件（不变式），
    // awaiting_choice 相位只被显式响应/取消退出——不在此推进的话相位行/侧栏
    // 「等待你的选择」会挂满整个后半回合直到 chat:done。镜像 auth 侧
    // chat:tool-auth-responded 的反查推进模式。
    if (answeredCid) advancePhase(answeredCid, "chat:ask-user-responded", {});
  }

  // ===== 删除 / 置顶会话（含撤销机制） =====
  const pendingDelete = ref<Map<string, { conv: Conversation; timer: ReturnType<typeof setTimeout> }>>(new Map());

  async function deleteConversation(id: string) {
    // 先清理该 id 的旧 pending（如果存在）
    const existing = pendingDelete.value.get(id);
    if (existing) { clearTimeout(existing.timer); pendingDelete.value.delete(id); }

    const conv = conversations.value.find((c) => c.id === id);
    const wasActive = activeConvId.value === id;

    // 乐观移除 UI
    conversations.value = conversations.value.filter((c) => c.id !== id);
    if (wasActive) {
      if (conversations.value.length > 0) {
        activeConvId.value = conversations.value[0].id;
        loadMessages(activeConvId.value);
      } else {
        activeConvId.value = null;
        messages.value = [];
      }
    }

    // 延迟 5 秒真正删除后端数据，期间可撤销
    const timer = setTimeout(async () => {
      try {
        await bridge.conversations.delete(id);
        clearConfigBlocked(id);
        configBlockedDrafts.value.delete(id);
        configDraftConversationEpochs.set(id, (configDraftConversationEpochs.get(id) ?? 0) + 1);
      } catch (e) {
        console.error("删除会话失败:", e);
        // 后端删除失败：恢复会话回列表（否则 5s 后会话凭空消失、数据仍在）。
        // 恢复形态镜像 undoDeleteConversation——按更新时间重排序 + 空位时恢复激活。
        if (conv) {
          conversations.value = [...conversations.value, conv].sort(
            (a, b) => parseDbTime(b.updated_at).getTime() - parseDbTime(a.updated_at).getTime(),
          );
          if (!activeConvId.value) {
            activeConvId.value = conv.id;
            loadMessages(conv.id);
          }
        }
      } finally {
        pendingDelete.value.delete(id);
      }
    }, 5000);

    if (conv) {
      pendingDelete.value.set(id, { conv, timer });
    }
  }

  /** 撤销删除：恢复会话到列表并取消后端删除 */
  function undoDeleteConversation(id: string) {
    const entry = pendingDelete.value.get(id);
    if (!entry) return false;
    clearTimeout(entry.timer);
    pendingDelete.value.delete(id);
    // 恢复会话到列表并按更新日期重排序
    conversations.value = [...conversations.value, entry.conv].sort(
      (a, b) => parseDbTime(b.updated_at).getTime() - parseDbTime(a.updated_at).getTime(),
    );
    // 如果之前是活跃会话，恢复
    if (!activeConvId.value) {
      activeConvId.value = entry.conv.id;
      loadMessages(entry.conv.id);
    }
    return true;
  }

  /** 当前是否有待撤销的删除 */
  const hasPendingDelete = computed(() => pendingDelete.value.size > 0);

  async function pinConversation(id: string, pinned: boolean) {
    try {
      await bridge.conversations.pin(id, pinned);
      // 更新本地状态并重新排序（pinned 优先，按 updated_at 降序）
      conversations.value = conversations.value
        .map((c) => (c.id === id ? { ...c, pinned } : c))
        .sort((a, b) => {
          if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
          // DB 时间串（UTC 无标记）与 touchConversation 写入的完整 ISO 混存，
          // 必须统一 parseDbTime——裸 new Date 对前者按本地解析，两种格式混比差 8h
          return parseDbTime(b.updated_at).getTime() - parseDbTime(a.updated_at).getTime();
        });
    } catch (e) {
      console.error("置顶操作失败:", e);
    }
  }

  /** 标记会话「刚交互」：把 updated_at 更新为当前时间并按时间重排（pinned 优先）。
   *  后端 create_message 会 bump DB 的 updated_at，但前端 conversations 数组不会自动刷新，
   *  故侧栏需主动 touch，否则卡片一直显示旧时间、也不置顶到列表上方。*/
  function touchConversation(id: string) {
    const now = new Date().toISOString();
    conversations.value = conversations.value
      .map((c) => (c.id === id ? { ...c, updated_at: now } : c))
      .sort((a, b) => {
        if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
        return new Date(b.updated_at).getTime() - new Date(a.updated_at).getTime();
      });
  }

  /** 把当前 streaming 状态冻结到最后一条 assistant 消息：
   *  - 末条 assistant 写入 content + content_blocks（thinking / text / tool_use，不含 result）
   *  - tool_result 组装成独立 user 消息插入末条之后（符合 Anthropic 协议：
   *    tool_result 必须在 user 消息里）
   *  调用方负责在之后重置 streaming 状态。
   *  多轮工具回合每轮 freeze 一次：thinking 耗时随轮落 thinkingDurations
   *  （中间轮即时显示）+ duration_ms 进 blocks（与后端落库同形态，重载前也有值）。*/
  function freezeCurrentAssistant() {
    const lastIdx = messages.value.length - 1;
    if (lastIdx < 0 || messages.value[lastIdx].role !== "assistant") return;

    const blocks: { type: string; [key: string]: unknown }[] = [];
    if (streamingThinking.value) {
      const durationMs =
        thinkingStartTime.value != null ? Date.now() - thinkingStartTime.value : null;
      blocks.push({
        type: "thinking",
        thinking: streamingThinking.value,
        ...(durationMs != null ? { duration_ms: durationMs } : {}),
      });
      // 本轮思考耗时登记（历史思考块 label 的第一优先数据源；重启后由
      // content_blocks 的 duration_ms 兜底）。thinkingStartTime 在 freeze 时
      // 尚未被 resetRoundStreaming 清掉——时序即此设计所依赖。
      if (durationMs != null) {
        const dur = formatThinkingMs(durationMs);
        const map = new Map(thinkingDurations.value);
        map.set(messages.value[lastIdx].id, dur);
        thinkingDurations.value = map;
      }
    }
    if (streamingText.value) {
      blocks.push({ type: "text", text: streamingText.value });
    }
    const resultBlocks: { type: string; [key: string]: unknown }[] = [];
    for (const call of streamingToolCalls.value.values()) {
      blocks.push({ type: "tool_use", id: call.id, name: call.name, input: call.arguments });
      if (call.result) {
        resultBlocks.push({
          type: "tool_result",
          tool_use_id: call.id,
          content: call.result.content,
          is_error: call.result.isError,
        });
        // 工具返图随行冻结为 Image 块，与后端落库同形态（[tool_result, image]）——
        // 否则 resetRoundStreaming 清空 live 渲染源后、DB 行加载前，汇报图从 UI
        // 消失（批次 Z 修复：历史渲染路径 parseResultRow 自然接管，零新增渲染位）
        for (const img of call.result.images ?? []) {
          resultBlocks.push({ type: "image", data: img.data, media_type: img.media_type });
        }
      }
    }

    const frozenText = streamingText.value;
    const frozenBlocks = JSON.stringify(blocks);
    messages.value = messages.value.map((msg, i) =>
      i === lastIdx ? { ...msg, content: frozenText, content_blocks: frozenBlocks } : msg,
    );
    if (resultBlocks.length > 0) {
      messages.value.push({
        id: "toolresult-" + Date.now(),
        conversation_id: activeConvId.value ?? "",
        role: "user",
        content: "",
        content_blocks: JSON.stringify(resultBlocks),
        token_count: null,
        error: null,
        created_at: new Date().toISOString(),
        rowid: 0,
        model: null,
      });
    }
  }

  // ===== 新建会话 =====
  async function createConversation(agentId: string, projectId?: string | null) {
    const conv = await bridge.conversations.create(agentId, undefined, projectId);
    // 未置顶的新会话插入到所有置顶会话之后、第一个未置顶之前
    const firstUnpinned = conversations.value.findIndex((c) => !c.pinned);
    if (firstUnpinned === -1) {
      conversations.value.push(conv);
    } else {
      conversations.value.splice(firstUnpinned, 0, conv);
    }
    selectConversation(conv.id, true); // 新会话归当前 scope 创建——scope 已正确
    return conv;
  }

  /** 会话运行时状态整体复位（reset 全清与 clearActiveConversation 切空间共用）。
   *  U3-5 ①：三份流式复位清单收敛单一真相源——reset / clearActiveConversation 曾
   *  各自手抄一份流式字段，逐字段漂移（reset 漏清 streamingToolCalls，
   *  clearActiveConversation 漏清 thinkingDuration / lastThinkingContent 与回合锚点，
   *  把上一会话/上一空间的流式与思考状态泄漏进新视图）。流式核心走
   *  resetRoundStreaming、回合锚点走 clearTurnAnchors；思考结论态
   *  （thinkingDuration / lastThinkingContent）整体清场时显式清——轮末仍需保留
   *  供展开查看，故不并入 resetRoundStreaming。 */
  function resetSessionRuntimeState() {
    clearSendTimeout();
    activeConvId.value = null;
    messages.value = [];
    // 2026-10-26 分桶：streams Map 常驻（跨视图跟踪真相源——done/超时收口），
    // 切空间不再碰任何桶字段（0.9.7 症状 2 的快照语义由桶天然成立）；回合级
    // 展示单值照清。
    thinkingDuration.value = null;
    lastThinkingContent.value = null;
    pendingProposals.value = new Map();
    pendingAuthRequests.value = new Map();
    pendingAskRequests.value = new Map();
    pendingRefs.value = [];
    channelView.value = null;
    clearChannelQueuedNotice();
    openTrajectoryNext.value = false;
  }

  function reset() {
    // 事件监听器由 useChatEvents 管理（App.vue 卸载时拆卸）；这里只清状态 + 超时
    conversations.value = [];
    resetSessionRuntimeState();
    // 彻底重置语义：全部流式桶一并清（切空间路径不动桶，彻底重置清）
    streams.value = new Map();
    draftText.value = "";
    configBlockedDrafts.value.clear();
    configBlockedConvs.value.clear();
    configDraftEpoch++;
    configDraftConversationEpochs.clear();
  }

  /** 清除当前选中会话（切项目空间时调用）：保留 conversations 列表与草稿，
   *  只重置激活会话相关状态，让右侧回到「欢迎/新建会话」态，不携带上个空间的会话。
   *  2026-10-26 分桶：桶常驻 = 在途跟踪天然保留，快照写入逻辑退役。*/
  function clearActiveConversation() {
    resetSessionRuntimeState();
    lastFinishReason.value = null;
    clearBudget();
  }


  /** 当前正在生成的会话 ID 集合（所有桶中 sending=true 的会话）。
   *  侧栏据此给会话卡片显示「生成中」状态 + 动画——每个会话独立监控，可精确到单卡。
   *  性能：依赖 streams Map 的 keys 迭代——事件层原地 mutate 桶字段不触发
   *  迭代失效（Sidebar/TaskPanel 40ms tick 重算约束，承 bgStreams 纪律）。*/
  const streamingConvIds = computed(() => {
    const ids = new Set<string>();
    for (const [cid, s] of streams.value) {
      if (s.sending) ids.add(cid);
    }
    return ids;
  });

  // ===== MA-1：delegation 子会话的编程式入口 =====
  // 委派子会话（kind='delegation'）不进侧栏列表，唯一入口是父会话委派卡片 /
  // 项目页任务列表的点击。二者都需要「打开该会话并直接落到轨迹 tab」，
  // 而 ChatPage 的 tab 是组件内部状态——用一次性标志传递意图。
  const openTrajectoryNext = ref(false);

  /** 打开（可能在列表外的）会话并直接落到轨迹 tab。附带刷新会话列表：
   *  委派子会话是后台新建的，当前 conversations 缓存里还没有它——不刷新的话
   *  activeConversation 查不到、头部标题/agent 名会空。 */
  async function openConversationAtTrajectory(id: string) {
    openTrajectoryNext.value = true;
    selectConversation(id);
    await loadConversations();
    // 导航一致性：委派子会话常在 conversations 缓存外（后台新建），上面的
    // selectConversation 未同步 scope——刷新列表后再补一次（子会话继承父项目）。
    syncProjectScope(id);
  }

  return {
    conversations, convLoading, convLoadError,
    activeConvId, activeConversation, highlightConvId,
    messages, msgLoading, hasMore, loadingMore, pagedOnce, pageCursor,
    msgLoadError, loadMoreError,
    sending, routerActive, streamingText, draftText, pendingImages, pendingFiles, pendingRefs, lastFinishReason, currentModel,
    configBlockedDraftCount, canRestoreConfigDraft, restoreConfigDraft,
    budget, updateBudget, modelSwitchNotice, updateModelSwitched, lastTurnRounds, switchedTo,
    streamingToolCalls, streamingThinking, summarizing, thinkingStartTime, thinkingDuration, lastThinkingContent, thinkingDurations,
    turnFirstIdx,
    // sendingConvId 暴露为只读（激活桶投影）：事件层 chat:start 据此区分「用户发起
    // 的回合」与「外部回合」（MA-3 消费 / 委派子会话——前者在 invoke 前已设本值）。
    sendingConvId,
    // 2026-10-26 分桶：streams Map 为流式真相源（事件层按 conversation_id 写桶，
    // 全局字段全是激活桶投影）；ensureStream/streamOf 是桶写入口（测试与事件层用）
    streams, ensureStream, streamOf, advancePhase, phaseOfConv,
    pendingAuthRequests, pendingProposals, lastErrors,
    lastFailedSend, clearConvError, setConvError,
    activeConvAuthRequest, backgroundAuthRequests, pendingProposal, lastError, lastErrorKind, lastErrorAgentId,
    isConfigBlocked, clearConfigBlocked,
    pendingAskRequests, activeConvAskRequest, backgroundAskRequests,
    streamingConvIds,
    loadConversations, selectConversation, loadMessages, loadMoreMessages,
    sendMessage, stopGeneration, respondToAuth, respondToProposal, respondToAsk,
    deleteConversation, undoDeleteConversation, hasPendingDelete, pinConversation,
    // 事件层调用的状态动作（freezeCurrentAssistant 把流式态冻结进末条 assistant）
    resetSendTimeout, clearSendTimeout, freezeCurrentAssistant, resetRoundStreaming, clearTurnAnchors,
    createConversation, clearActiveConversation, reset, addPendingRef,
    openTrajectoryNext, openConversationAtTrajectory,
    delegationChildByToolUse, bindDelegationChild,
    // 频道 v1：视图（头部统筹者胶囊 / @ 弹层候选）+ 在途插话提示 + 治理后刷新
    channelView, refreshChannelView, channelQueuedNotice,
    // Steer（1v1 生成中插话）：「排队中」角标集合（ChatMessages 按消息 id 查询渲染）
    // + 插话打断的 abort 预告（事件层据此静默衔接，不显「已手动停止」）
    queuedSteerIds, steerAbortExpected,
  };
});
