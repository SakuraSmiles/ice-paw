// composables/useChatEvents.ts
// Tauri 流式事件 → chat store 状态 的接线层。从 stores/chat.ts 的「G 区」抽出，
// 让 store 回归「纯状态 + 动作」，事件监听副作用集中在此 composable。
//
// 职责：注册 13 个 chat:* 事件监听器，把 payload 映射为对 chat store 的状态变更。
// 不持有业务状态——所有状态都在 store 里，这里只做「事件 → store 动作/赋值」。
// 例外：recentErrorConvs（chat:error ↔ chat:done(abort) 的本会话协调标志）是纯事件层
// 的瞬态簿记，与 store 长期状态无关，故留在本 composable 内。
//
// 生命周期：App.vue 在 onMounted 调 `const cleanup = await useChatEvents()`，
// onUnmounted 调 cleanup() 拆卸监听器（补齐此前缺失的 teardown）。
// 返回的 cleanup 可重复调用安全（幂等）。

import { listen } from "@tauri-apps/api/event";
import { useChatStore } from "../stores/chat";
import { friendlyError } from "../utils/errors";
import { formatThinkingMs } from "../utils/format";
import { notifyApprovalNeeded, notifySelfCheck } from "../utils/systemNotify";
import { showRouterFailureNotice, clearRouterFailureNotice } from "./useRouterFailureNotice";
import type {
  ChatStartPayload,
  ChatAssistantStartPayload,
  ChatChunkPayload,
  ChatDonePayload,
  ChatErrorPayload,
  ChatToolCallStartPayload,
  ChatToolCallDeltaPayload,
  ChatToolCallEndPayload,
  ChatToolResultPayload,
  ChatThinkingPayload,
  ChatProcessingPayload,
  ChatRetryingPayload,
  ChatRoundStatePayload,
  ChatSummaryStartedPayload,
  ChatSummaryInjectedPayload,
  ToolAuthRequestPayload,
  AskUserRequestPayload,
  DelegationAuthRequestPayload,
  ConfigProposalPayload,
  DelegationStartedPayload,
  ChatBudgetPayload,
  ChatModelSwitchedPayload,
  ChatRouterStatePayload,
  ChatRouterReportPayload,
  ChatRouterFailedPayload,
} from "../types";

export async function useChatEvents(): Promise<() => void> {
  const chat = useChatStore();
  const unlisteners: Array<() => void> = [];

  // dev 通路自检（生产构建 import.meta.env.DEV=false 自动消失）：启动即直发
  // 一条系统通知，一眼分流「链路断」vs「触发逻辑问题」（hasFocus/blur）
  if (import.meta.env.DEV) void notifySelfCheck();
  /** 刚收到 chat:error、等待配套 chat:done(abort) 的会话集合。后端在 chat:error 后会
   *  再 emit 一次 chat:done(abort) 做收尾，据此跳过 freeze（不覆盖错误文案）+
   *  不设 lastFinishReason（避免误显「已手动停止」）——错误以 chat:error 文案为准。*/
  const recentErrorConvs = new Set<string>();

  /** 订阅 Tauri 事件并自动登记取消函数 */
  async function subscribe<T>(event: string, handler: (event: { payload: T }) => void) {
    const u = await listen<T>(event, handler);
    unlisteners.push(u);
  }

  await subscribe<ChatStartPayload>("chat:start", (e) => {
    const cid = e.payload.conversation_id;
    chat.clearConfigBlocked(cid);
    chat.advancePhase(cid, "chat:start", {});
    // 2026-10-26 分桶：桶置位无条件（后台会话的 start 同样标志「在途」——
    // 侧栏 streamingConvIds / 委派卡兜底都靠它；旧架构靠 chunk 的 bgStreams.set
    // 兜住，桶架构由 start 权威置位）。锚（sendingConvId）**不在此设**——外部
    // 回合判据 = 锚 ≠ 本会话，锚由 sendMessage 用户路径独占设置。UI 操作
    // （loadMessages/占位 push/patch）仍按激活过滤。
    const startStream0 = chat.ensureStream(cid);
    startStream0.routerActive = false; // Router 模式下的 @ 直通仍是普通模型回合。
    startStream0.sending = true;
    if (cid !== chat.activeConvId) return;
    // 外部回合（MA-3 消费 / 委派子会话）：incoming user 行已由后端落库（带来源
    // 标注双块），本地列表没有这条——不刷新的话来件卡要等切走再切回才出现、
    // 回复看起来凭空流出。chat:start 时权威刷新一次，来件卡与 assistant 占位
    //（DB 已建）一起带入，**勿再本地 push 占位**（会与 DB 行重复）。
    // 判据 = 桶的 sendingConvId 不是本会话：用户自己发起的回合（乐观气泡已在
    // 列表、占位走本地 push）与消费回合在此分叉；hold 批准路径同样经此（spawn
    // 的回合照常 emit chat:start）。
    // 频道回合恒走权威刷新（2026-09-11）：占位行虽已出生打标 sender，但本地
    // push 的占位没有该字段（chat:start payload 不带）——群聊 live 流的成员
    // 回复要第一时间带头像昵称，只能从 DB 行取；用户消息 DB 行也已落库，整列
    // 权威替换零重复。
    const ucb = e.payload.user_content_blocks;
    const isChannelConv = chat.activeConversation?.kind === "channel";
    const startStream = chat.ensureStream(e.payload.conversation_id);
    if ((!ucb && startStream.sendingConvId !== e.payload.conversation_id) || isChannelConv) {
      // sending 即刻置位（等 assistant-start 才置的话 pipeline 段——历史加载/
      // 摘要/OCR 可达数秒——侧栏无「生成中」、停止钮不出现；纯文本回合尤明显）。
      // 60s 超时侧安全：chat:processing 不过滤会话恒重置计时，sendingConvId
      // 为 null 时超时回调直接 return，不误翻转（回合由 chat:done 收尾）。
      startStream.sending = true;
      void chat.loadMessages(e.payload.conversation_id);
      return;
    }
    // 含附件时：用后端 materialize 后的 content_blocks（含提取正文 Text 块）patch 乐观
    // 用户消息——前端发送时只放了 Attachment 占位卡片、拿不到提取正文，不 patch 的话
    // 附件详情弹窗会全程显示「无提取文本」（要等切换会话重载才恢复）。
    if (ucb) {
      for (let i = chat.messages.length - 1; i >= 0; i--) {
        if (chat.messages[i].role === "user") {
          chat.messages[i] = { ...chat.messages[i], content_blocks: ucb };
          break;
        }
      }
    }
    chat.messages.push({
      id: e.payload.assistant_message_id,
      conversation_id: e.payload.conversation_id,
      role: "assistant",
      content: "",
      content_blocks: "[]",
      token_count: null,
      error: null,
      created_at: new Date().toISOString(),
      rowid: 0,
      model: chat.currentModel,
    });
  });

  // chat:processing — send_message 重处理阶段心跳（Pipeline 入口/出口 + OCR 每张图）。
  // 唯一目的：重置 60s 静默超时窗口。后端在 chat:start 之前会跑 Pipeline / OCR / 写库
  // 等串行重活，多图 OCR 易超 60s；前端在收到第一个 chunk / chunk 之前的任何
  // 重处理事件都应折算为「后端还在跑」的信号。不渲染 UI 文案（处理"消息在哪"
  // 已经在 chat:start 那一刻确定；本事件只是防 60s 误判超时）。
  // session-events（Phase 0）的硬规则是"事实才入日志"，处理进度不是事实。
  // ⚠️ 勿加 activeConvId 过滤：sending 是全局单份，用户切走会话后 OCR 仍在跑，
  // 心跳按会话过滤会让 60s 计时器照常误判（与 chunk 处理器的 bgStreams 路径
  // 同理——后台会话的活动同样证明「后端还在跑」）。
  await subscribe<ChatProcessingPayload>("chat:processing", () => {
    chat.resetSendTimeout();
  });

  // Router 只有调度/任务状态，没有模型占位或可冻结的流式回答。
  await subscribe<ChatRouterStatePayload>("chat:router-state", (e) => {
    const { conversation_id: cid, active } = e.payload;
    if (active) {
      const stream = chat.ensureStream(cid);
      if (!stream.routerActive) {
        chat.resetRoundStreaming(cid);
        chat.clearTurnAnchors(cid);
        chat.advancePhase(cid, "chat:done", {});
        chat.advancePhase(cid, "chat:start", {});
        chat.clearConfigBlocked(cid);
        stream.round = 0;
        stream.elapsedMs = 0;
        stream.switchedTo = null;
        if (cid === chat.activeConvId) {
          chat.lastFinishReason = null;
          chat.lastTurnRounds = null;
          chat.lastFailedSend = null;
          void chat.loadMessages(cid);
        }
      }
      stream.routerActive = true;
      stream.sending = true;
      stream.sendingConvId = cid;
      chat.resetSendTimeout(); // 每 15 s 心跳续期，不重置审批/选择相位。
      return;
    }
    const stream = chat.streamOf(cid);
    // 已进入 @ 直通的普通回合时，迟到的 Router 收尾不得清掉新流。
    if (stream?.routerActive) {
      stream.routerActive = false;
      stream.sending = false;
      stream.switchedTo = null;
      chat.advancePhase(cid, "chat:done", {});
      chat.clearTurnAnchors(cid);
      chat.resetRoundStreaming(cid);
      chat.pendingAuthRequests.delete(cid);
      chat.pendingAskRequests.delete(cid);
      chat.pendingProposals.delete(cid);
      if ([...chat.streams.values()].some((s) => s.sending)) chat.resetSendTimeout();
      else chat.clearSendTimeout();
    }
    if (cid === chat.activeConvId && !stream?.sending) void chat.loadMessages(cid);
  });

  await subscribe<ChatRouterReportPayload>("chat:router-report", (e) => {
    const cid = e.payload.conversation_id;
    if (cid !== chat.activeConvId) return;
    // 补齐新子会话的 parent 边，任务汇报卡才能核验来源并提供跳转。
    void chat.loadConversations();
    void chat.loadMessages(cid);
  });

  await subscribe<ChatRouterFailedPayload>("chat:router-failed", (e) => {
    // 无法写入 checkpoint 的兜底错误仍需可见；结束由 router-state false 收口。
    showRouterFailureNotice(e.payload);
  });

  // 摘要压缩进行中信号（0.9 阶段提示）：气泡 footer「压缩历史消息中」的驱动。
  // 摘要发生在 Pipeline 起点、先于 chat:start，故不依赖 sending；按激活会话过滤
  // 防后台会话的摘要事件污染当前会话 footer。summary 是同步阻塞的 LLM 调用，
  // 顺带 resetSendTimeout 撑住 60s 静默窗口。
  await subscribe<ChatSummaryStartedPayload>("chat:summary-started", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:summary-started", {});
    if (e.payload.conversation_id !== chat.activeConvId) return;
    chat.resetSendTimeout();
    chat.ensureStream(e.payload.conversation_id).summarizing = true;
  });

  // 摘要完成收尾（仅成功路径 emit；失败/返回空走确定性折叠无此事件——由首 token /
  // assistant-start 兜底复位）。此前前端未订阅此事件，本次为阶段提示接上。
  await subscribe<ChatSummaryInjectedPayload>("chat:summary-injected", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:summary-injected", {});
    if (e.payload.conversation_id !== chat.activeConvId) return;
    const s = chat.streamOf(e.payload.conversation_id);
    if (s) s.summarizing = false;
  });

  // MA-1 UX：委派子会话创建成功即通知——刷新会话列表让子会话行立刻可见
  //（任务胶囊有数据、运行中委派卡片可跳）。child_conversation_id 此刻起即可达，
  // 不必等完成时的 tool_result 回传。
  // tool_use_id 同时登记进 store 映射：同轮多卡并行委派时，每张 running 卡
  // 按自己的 tool_use id 精确跳转（旧行为所有卡都跳会话级唯一的 streaming 子会话）。
  await subscribe<DelegationStartedPayload>("chat:delegation-started", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:delegation-started", {});
    const { tool_use_id, child_conversation_id } = e.payload;
    if (tool_use_id && child_conversation_id) {
      chat.bindDelegationChild(tool_use_id, child_conversation_id);
    }
    void chat.loadConversations();
  });

  // 会话级 token 预算：每轮 usage 累计后 / 触顶提醒 / 终止前各发一次。
  // 按激活会话过滤——后台会话的预算事件不触 HUD。
  await subscribe<ChatBudgetPayload>("chat:budget", (e) => {
    if (e.payload.conversation_id !== chat.activeConvId) return;
    chat.updateBudget(e.payload);
  });

  // 降级换档（B2-S3 + 2026-11-04 诚实化）：toast 之外，桶内常驻当前档位
  // （头部模型位 / cursor-bar 胶囊读它）——后台会话同样写桶（toast 只弹激活的）。
  await subscribe<ChatModelSwitchedPayload>("chat:model-switched", (e) => {
    chat.updateModelSwitched(e.payload.conversation_id, e.payload);
  });

  // 限流/网络退避（批 2 相位状态机）：chat:retrying → 桶相位 retrying（带
  // attempt/max）；重置 60s 心跳（退避 sleep 期间无数据事件，超时探测白跑）。
  await subscribe<ChatRetryingPayload>("chat:retrying", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:retrying", {
      attempt: e.payload.attempt,
      max_attempts: e.payload.max_attempts,
      reason: e.payload.reason,
    });
    chat.resetSendTimeout();
  });

  // 轮性能快照（批 2 进程感）：后端每流后 emit（前端此前零订阅）——轮号/
  // 回合累计时长进桶，气泡相位行 / cursor-bar 的「第 N 轮 · Xs」数据源。
  await subscribe<ChatRoundStatePayload>("chat:round-state", (e) => {
    const s = chat.ensureStream(e.payload.conversation_id);
    s.round = e.payload.round;
    s.elapsedMs = e.payload.elapsed_ms;
  });

  // 多轮工具调用：每轮工具执行完毕后，后端创建下一轮 assistant 占位并 emit。  // 前端据此冻结上一条 assistant（写入 tool_use/text/thinking）+ 插入 user(tool_result)
  // + 重置 streaming 状态 + push 新占位。
  await subscribe<ChatAssistantStartPayload>("chat:assistant-start", (e) => {
    const aid = e.payload.conversation_id;
    chat.advancePhase(aid, "chat:assistant-start", {});
    // 桶置位无条件（后台会话的多轮续跑同样在途；UI 部分按激活过滤）
    chat.ensureStream(aid).sending = true;
    if (aid !== chat.activeConvId) {
      // 后台会话多轮：上一轮已由后端落库（切回走 loadMessages 读 DB），这里只清桶的
      // 轮级流式字段（勿 freeze——freeze 写 messages 数组只属于激活会话）。不清的话
      // 后台会话的 streamingText/thinking/toolCalls 跨轮累积，切回时当前轮气泡会把
      // 前几轮正文串进来（P1-2）。
      chat.resetRoundStreaming(aid);
      return;
    }
    chat.resetSendTimeout();
    chat.freezeCurrentAssistant();
    chat.resetRoundStreaming();
    // 频道回合：新占位继承列表内上一条 assistant 的成员身份（payload 只有
    // message_id 不带 sender；同回合执行成员不变，继承即正确）。1v1 上一条
    // 恒 null → 与旧行为一致零标注。
    const prevChannelSender = (() => {
      for (let i = chat.messages.length - 1; i >= 0; i--) {
        if (chat.messages[i].role === "assistant") return chat.messages[i].sender_agent_id ?? null;
      }
      return null;
    })();
    chat.messages.push({
      id: e.payload.message_id,
      conversation_id: e.payload.conversation_id,
      role: "assistant",
      content: "",
      content_blocks: "[]",
      token_count: null,
      error: null,
      created_at: new Date().toISOString(),
      rowid: 0,
      // 换档诚实化：轮 ≥1 的占位带后端实际模型（payload.model；缺席回落
      // currentModel——轮 0 恒主档，两者等价）
      model: e.payload.model ?? chat.currentModel,
      sender_agent_id: prevChannelSender,
    });
  });

  await subscribe<ChatChunkPayload>("chat:chunk", (e) => {
    const cid = e.payload.conversation_id;
    chat.advancePhase(cid, "chat:chunk", {});
    // 2026-10-26 分桶：写自己会话的桶（激活/后台分叉消灭——数据常驻各自桶）。
    // 原地 mutate 字段（勿整替 Map）：streamingConvIds 遍历 streams keys，
    // 整替会让 Sidebar/项目列表/任务台账等全部消费方在委派生成的每个
    // 40ms tick 重算重渲染；字段变化不触 keys 迭代依赖。
    const s = chat.ensureStream(cid);
    s.streamingText += e.payload.delta;
    // 数据到达即在途（对齐旧 bgStreams.set 键语义：后台 chunk 标志会话流式，
    // 切回时 sending 恢复渲染——start 置位之外的兜底，幂等）
    if (!s.sending) s.sending = true;
    if (cid !== chat.activeConvId) return; // 后台：不触活跃 UI / messages
    chat.resetSendTimeout();
    // 首 token 复位「压缩中」：摘要失败的确定性折叠路径无 summary-injected 收尾，
    // 流式一旦开始即表明摘要阶段已过（纯文本回合无 assistant-start 兜底，只能靠这里）。
    s.summarizing = false;
    // ⚠️ 勿把 streamingText 同步进 messages 末条（旧行为：每 chunk 整替数组元素 →
    // 七个 O(N) computed 全量重算 + 全列表重渲染，大 session 主线程饥饿）。流式正文
    // 由 ChatMessages 的 itemText 直读激活桶，落库/冻结路径（freezeCurrentAssistant）
    // 不依赖此同步。
  });

  // ---- 工具调用事件（激活会话专属 UI 状态：后台会话的工具轮由 done 落库收尾） ----
  await subscribe<ChatToolCallStartPayload>("chat:tool-call-start", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:tool-call-start", { name: e.payload.name });
    if (e.payload.conversation_id !== chat.activeConvId) return;
    chat.resetSendTimeout();
    const s = chat.ensureStream(e.payload.conversation_id);
    s.streamingToolCalls.set(e.payload.id, {
      id: e.payload.id,
      name: e.payload.name,
      arguments: "",
      ended: false,
    });
  });

  await subscribe<ChatToolCallDeltaPayload>("chat:tool-call-delta", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:tool-call-delta", {});
    if (e.payload.conversation_id !== chat.activeConvId) return;
    chat.resetSendTimeout();
    const s = chat.ensureStream(e.payload.conversation_id);
    const call = s.streamingToolCalls.get(e.payload.id);
    if (call) call.arguments += e.payload.delta;
  });

  await subscribe<ChatToolCallEndPayload>("chat:tool-call-end", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:tool-call-end", {});
    if (e.payload.conversation_id !== chat.activeConvId) return;
    chat.resetSendTimeout();
    const s = chat.ensureStream(e.payload.conversation_id);
    const call = s.streamingToolCalls.get(e.payload.id);
    if (call) call.ended = true;
  });

  await subscribe<ChatToolResultPayload>("chat:tool-result", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:tool-result", {});
    if (e.payload.conversation_id !== chat.activeConvId) return;
    chat.resetSendTimeout();
    const s = chat.ensureStream(e.payload.conversation_id);
    const call = s.streamingToolCalls.get(e.payload.tool_use_id);
    if (call) {
      call.result = {
        content: e.payload.content,
        isError: e.payload.is_error,
        durationMs: e.payload.duration_ms,
        // 工具回传图（2026-10-26 live 展示——落库前的工具行展开数据源）
        images: e.payload.images?.map((im) => ({ data: im.data, media_type: im.media_type })),
      };
    }
  });

  // ---- 思考过程 ----
  await subscribe<ChatThinkingPayload>("chat:thinking", (e) => {
    const cid = e.payload.conversation_id;
    chat.advancePhase(cid, "chat:thinking", {});
    const s = chat.ensureStream(cid);
    if (!s.streamingThinking) s.thinkingStartTime = Date.now();
    s.streamingThinking += e.payload.content;
    if (!s.sending) s.sending = true; // 同 chunk：数据到达即在途
    if (cid === chat.activeConvId) chat.resetSendTimeout();
  });

  await subscribe<ChatDonePayload>("chat:done", (e) => {
    const cid = e.payload.conversation_id;
    chat.advancePhase(cid, "chat:done", {});
    if (cid !== chat.activeConvId) {
      // 后台会话完成：后端已把最终态落库，清桶即可（不触活跃 UI，无需前端 freeze）
      chat.streams.delete(cid);
      recentErrorConvs.delete(cid);
      return;
    }
    // 错误后的配套 chat:done(abort)：chat:error 已是终态（写了错误文案 + 重置），
    // 这里只做最小收尾——不 freeze（会覆盖错误文案）、不设 lastFinishReason（会误显「已手动停止」）。
    if (recentErrorConvs.has(cid)) {
      recentErrorConvs.delete(cid);
      chat.clearSendTimeout();
      const s0 = chat.streamOf(cid);
      if (s0) {
        s0.sending = false;
        s0.switchedTo = null;
      }
      chat.clearTurnAnchors();
      chat.resetRoundStreaming();
      return;
    }
    chat.clearSendTimeout();
    chat.clearTurnAnchors(); // 回合结束：streaming 视图（代码块折叠）一次性沉淀
    chat.lastFailedSend = null; // 成功完成 → 失败重发依据失效
    // 换档诚实化：回合结束清档位胶囊（下回合从主档起跑——头部随之回实配值）
    {
      const sw = chat.streamOf(cid);
      if (sw) sw.switchedTo = null;
    }

    // 记录思考耗时与内容（formatThinkingMs 与 freezeCurrentAssistant 共用同一
    // 格式化真相源；freeze 里也 set 过同 id——此处按后端权威 message_id 双写，幂等）
    if (chat.thinkingStartTime) {
      const dur = formatThinkingMs(Date.now() - chat.thinkingStartTime);
      chat.thinkingDuration = dur;
      chat.lastThinkingContent = chat.streamingThinking || null;
      const asstMsgId = e.payload.message_id;
      if (asstMsgId) {
        const map = new Map(chat.thinkingDurations);
        map.set(asstMsgId, dur);
        chat.thinkingDurations = map;
      }
    }

    // 冻结最后一条 assistant（把本轮 streaming 文本/思考/工具调用写入其 content_blocks，
    // tool_result 分离为独立 user 消息）。替代旧的「打包全部 streamingToolCalls 进末条」
    // —— 那会把 tool_result 也塞进 assistant，违反 Anthropic 协议。
    chat.freezeCurrentAssistant();

    // M3：abort 时若目标 assistant 在 freeze 后仍为空（无内容无 blocks，后端已删 DB 行），
    // 前端同步移除，避免残留空气泡。
    if (e.payload.finish_reason === "abort") {
      const doneId = e.payload.message_id;
      chat.messages = chat.messages.filter(
        (m) => !(m.id === doneId && m.role === "assistant" && !m.content && (!m.content_blocks || m.content_blocks === "[]")),
      );
    }

    const doneStream = chat.streamOf(cid);
    if (doneStream) doneStream.sending = false;
    chat.resetRoundStreaming();
    // Steer 插话打断的 abort：静默衔接（设计稿 §11 transition prompt deferred）——
    // 不设 lastFinishReason（否则误显「已手动停止」）。预告在任何 chat:done 到达时
    // 无条件消费（Steer P3 4.2：预告是单回合一次性信号，跨回合/跨会话残留只会
    // 让后续 abort 判定失真；自然 stop、他会话 done 同样失效清掉）。
    const steerAbort = chat.steerAbortExpected === cid;
    chat.steerAbortExpected = null;
    chat.lastFinishReason = steerAbort && e.payload.finish_reason === "abort"
      ? null
      : e.payload.finish_reason;
    // 回合轮数事实（与 turn_ended.rounds 同源）：finish_reason=tool_use 提示行
    // 文案用；旧后端缺席 → null 回落通用文案
    chat.lastTurnRounds = e.payload.rounds ?? null;
    // 用 message_id 定位最终 assistant（freezeCurrentAssistant 可能已在末尾插入 user 消息，
    // 不能再假设末条索引），更新其 token_count
    if (e.payload.usage) {
      const doneId = e.payload.message_id;
      chat.messages = chat.messages.map((msg) =>
        msg.id === doneId && msg.role === "assistant"
          ? { ...msg, token_count: e.payload.usage!.completion_tokens }
          : msg,
      );
    }
  });

  // 消息已保存、下一回合尚未开始：仅展示配置阻塞，不碰正在运行的回合或等待 done。
  await subscribe<{ conversation_id: string; agent_id: string; message: string }>("chat:config-blocked", (e) => {
    const { conversation_id, agent_id, message } = e.payload;
    chat.setConvError(conversation_id, message, "agent.config", agent_id);
  });

  await subscribe<ChatErrorPayload>("chat:error", (e) => {
    const cid = e.payload.conversation_id;
    chat.advancePhase(cid, "chat:error", {});
    // 标记：后端会紧跟一次 chat:done(abort) 收尾，chat:done 据此跳过 freeze + lastFinishReason
    recentErrorConvs.add(cid);
    if (cid !== chat.activeConvId) {
      // 后台会话出错：清桶（用户切回时走 DB 加载，看到错误态）
      chat.streams.delete(cid);
      return;
    }
    chat.clearSendTimeout();
    const es = chat.streamOf(cid);
    if (es) es.sending = false;
    chat.clearTurnAnchors();
    // P1-1：出错先冻结已生成的部分内容（文本/思考/工具结果），再清桶——否则中途
    // 出错会把已经流出的部分回答一并丢弃。分桶后流式正文只住桶（msg.content 恒空），
    // 不先冻则下方 map 恒命中 content==="" 分支、只写一句「错误: …」。与停止路径
    // （done(abort)→freeze 保留部分内容）对齐。
    chat.freezeCurrentAssistant();
    chat.resetRoundStreaming();
    chat.lastFinishReason = null;
    chat.lastTurnRounds = null; // 错误回合无轮数语义，提示行判据同步失效
    // 错误横幅按会话隔离：只写到出错会话（此处 cid === activeConvId，已过上方 early-return）
    // kind 为后端单一真相源 slug（llm.auth 等），横幅据此挂「去检查配置」行动按钮
    chat.setConvError(cid, friendlyError(e.payload.message), e.payload.kind ?? "internal");
    // 用 message_id 定位出错的 assistant（多轮工具下不能遍历改所有 assistant）
    const errId = e.payload.message_id;
    chat.messages = chat.messages.map((msg) => {
      if (msg.id === errId && msg.role === "assistant") {
        const friendly = friendlyError(e.payload.message);
        if (msg.content === "") {
          return { ...msg, content: `错误: ${friendly}`, error: friendly };
        }
        if (!msg.error) {
          return { ...msg, content: msg.content + `\n\n[生成中断: ${e.payload.message}]`, error: e.payload.message };
        }
      }
      return msg;
    });
  });

  // ---- 审批系统通知（恰一次语义）----
  // 触发条件 = 请求存活期间应用失焦：到达时已失焦 → 立即发；到达时聚焦 →
  // 首次 blur 补发。只判「到达瞬间」会漏掉「盯着卡片出现再切走」的时序
  //（生产实案 2026-09-03：dev 实测盯着审批卡片出来后切后台，一条通知都没有）。
  // blur 覆盖切应用/点任务栏，visibilitychange 兜最小化；request_id 簿记保证
  // 恰好一条、多触发源不重发。
  const notifiedApprovalIds = new Set<string>();
  function maybeNotifyPendingApprovals() {
    if (import.meta.env.DEV) {
      console.info(
        "[审批通知] 触发检查: hasFocus=", document.hasFocus(),
        " auth挂起=", chat.pendingAuthRequests.size,
        " proposal挂起=", chat.pendingProposals.size,
        " 已通知=", notifiedApprovalIds.size,
      );
    }
    if (document.hasFocus()) return;
    const live = new Set<string>();
    for (const { payload } of chat.pendingAuthRequests.values()) {
      live.add(payload.request_id);
      if (notifiedApprovalIds.has(payload.request_id)) continue;
      notifiedApprovalIds.add(payload.request_id);
      // 委派授权条目（判别 = agent_name 字段）文案带目标 agent + 任务摘要；
      // 传 request_id：Windows toast 带批准/拒绝按钮（点击直接应答，scope=once
      // + 无预授权档 = 逐次审批——结构化档位选择只在应用内卡片）
      const body = "agent_name" in payload
        ? `委派给 ${payload.agent_name}：${payload.task.slice(0, 60)}`
        : payload.reason ? `${payload.tool_name}：${payload.reason}` : payload.tool_name;
      void notifyApprovalNeeded("IcePaw · 等待你的批准", body, payload.request_id);
    }
    for (const p of chat.pendingProposals.values()) {
      live.add(p.request_id);
      if (notifiedApprovalIds.has(p.request_id)) continue;
      notifiedApprovalIds.add(p.request_id);
      // 提案不传 request_id：批准需应用内看 diff / 填 key，toast 保持纯提醒
      void notifyApprovalNeeded("IcePaw · 收到配置提案", p.summary);
    }
    for (const { payload } of chat.pendingAskRequests.values()) {
      live.add(payload.request_id);
      if (notifiedApprovalIds.has(payload.request_id)) continue;
      notifiedApprovalIds.add(payload.request_id);
      // 选择题不传 request_id：toast 按钮只有批准/拒绝两态，装不下选项——
      // 纯提醒指引用户回应用内点选
      void notifyApprovalNeeded("IcePaw · 等待你的选择", payload.question.slice(0, 80));
    }
    // 瘦身：清掉已不在挂起集合的 id（审批已处理/超时），防长会话 Set 无界增长
    for (const id of notifiedApprovalIds) if (!live.has(id)) notifiedApprovalIds.delete(id);
  }
  window.addEventListener("blur", maybeNotifyPendingApprovals);
  function onVisibilityHidden() {
    if (document.visibilityState === "hidden") maybeNotifyPendingApprovals();
  }
  document.addEventListener("visibilitychange", onVisibilityHidden);

  // ---- 工具授权请求 ----（始终按 convId 存，不丢后台会话；cancel 时按 request_id 清）
  await subscribe<ToolAuthRequestPayload>("chat:tool-auth-request", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:tool-auth-request", {});
    const m = new Map(chat.pendingAuthRequests);
    // receivedAt 驱动 120s 倒计时渲染（与后端 TIMEOUT 同步到期自动消失）
    m.set(e.payload.conversation_id, { payload: e.payload, receivedAt: Date.now() });
    chat.pendingAuthRequests = m;
    maybeNotifyPendingApprovals(); // 失焦才真发（内部守卫），fire-and-forget
  });
  // ---- 委派授权请求 ----（delegate_to_agent 建子会话前的信任决策点）----
  // 与工具授权共用 pendingAuthRequests 栈与 oneshot 应答通道：120s 倒计时 /
  // cancel 清 / responded 清 / 失焦恰一次通知全部机制自动继承；卡片按
  // payload 形状（agent_name 字段）渲染委派变体（目标 agent + 任务 + 预授权档）
  await subscribe<DelegationAuthRequestPayload>("chat:delegation-auth-request", (e) => {
    const m = new Map(chat.pendingAuthRequests);
    m.set(e.payload.conversation_id, { payload: e.payload, receivedAt: Date.now() });
    chat.pendingAuthRequests = m;
    // 委派授权等待也是「等待用户」相位（批次 Z 补接线）——复用 awaiting_approval
    // 臂；退出天然闭环（respond 走后端单一 emit 点 chat:tool-auth-responded，
    // 上方 responded 订阅按 request_id 反查推进，与工具授权同栈）
    chat.advancePhase(e.payload.conversation_id, "chat:tool-auth-request", {});
    maybeNotifyPendingApprovals();
  });
  /** 按 request_id 从 pendingAuthRequests 删条目（单会话单活请求，Map 按 convId 键） */
  function dropAuthEntry(requestId: string) {
    const m = new Map(chat.pendingAuthRequests);
    for (const [cid, entry] of m) {
      if (entry.payload.request_id === requestId) { m.delete(cid); break; }
    }
    chat.pendingAuthRequests = m;
  }
  await subscribe<{ request_id: string; conversation_id: string; reason: string }>(
    "chat:tool-auth-request-cancel",
    (e) => {
      dropAuthEntry(e.payload.request_id);
      chat.advancePhase(e.payload.conversation_id, "chat:tool-auth-request-cancel", {});
    },
  );
  // 应答已发生（前端卡片或系统 toast 按钮任一路径，单一 emit 入口在 Rust
  // approval_toast）——toast 按钮路径前端无乐观删，全靠此事件清条目，
  // 否则卡片残留到 120s 超时。invoke 路径 store 已乐观删，此处幂等双保险。
  await subscribe<{ request_id: string; allowed: boolean }>(
    "chat:tool-auth-responded",
    (e) => {
      // responded payload 无 conversation_id——先从条目反查（删前）再清，
      // 相位从 awaiting_approval 恢复执行态
      let rCid: string | null = null;
      for (const [cid, entry] of chat.pendingAuthRequests) {
        if (entry.payload.request_id === e.payload.request_id) { rCid = cid; break; }
      }
      dropAuthEntry(e.payload.request_id);
      if (rCid) chat.advancePhase(rCid, "chat:tool-auth-responded", {});
    },
  );

  // ---- 配置提案请求 ----（始终按 convId 存，不丢后台会话；cancel 时按 request_id 清）
  await subscribe<ConfigProposalPayload>("chat:config-proposal", (e) => {
    const m = new Map(chat.pendingProposals);
    m.set(e.payload.conversation_id, e.payload);
    chat.pendingProposals = m;
    maybeNotifyPendingApprovals();
  });
  // ---- 用户选择请求（ask_user，2026-09-30）----
  // 按 convId 存（同授权/提案路由模型）：激活会话内联选择卡 / 后台会话通知栈；
  // 常驻等待无超时——清条目只有两路：用户作答（invoke 乐观删）或后端 cancel
  //（用户停止生成时 emit chat:ask-user-request-cancel）。
  await subscribe<AskUserRequestPayload>("chat:ask-user-request", (e) => {
    chat.advancePhase(e.payload.conversation_id, "chat:ask-user-request", {});
    const m = new Map(chat.pendingAskRequests);
    m.set(e.payload.conversation_id, { payload: e.payload, receivedAt: Date.now() });
    chat.pendingAskRequests = m;
    maybeNotifyPendingApprovals(); // 失焦才真发（内部守卫），fire-and-forget
  });
  await subscribe<{ request_id: string; conversation_id: string; reason: string }>(
    "chat:ask-user-request-cancel",
    (e) => {
      const m = new Map(chat.pendingAskRequests);
      for (const [cid, entry] of m) {
        if (entry.payload.request_id === e.payload.request_id) { m.delete(cid); break; }
      }
      chat.pendingAskRequests = m;
      chat.advancePhase(e.payload.conversation_id, "chat:ask-user-request-cancel", {});
    },
  );
  await subscribe<{ request_id: string; conversation_id: string; reason: string }>(
    "chat:config-proposal-cancel",
    (e) => {
      const m = new Map(chat.pendingProposals);
      const cur = m.get(e.payload.conversation_id);
      // request_id 守卫：仅当当前条目仍是这个已失效请求时才删，
      // 避免误删同 conv 后到的、更新的活提案（同会话工具串行执行，但 cancel
      // 与新 proposal 事件到达顺序无保证）
      if (cur && cur.request_id === e.payload.request_id) {
        m.delete(e.payload.conversation_id);
        chat.pendingProposals = m;
      }
    },
  );

  /** 拆卸所有已注册的 Tauri 事件监听器 + 审批通知 DOM 监听 + 发送超时（幂等，可重复调用） */
  function destroyEvents() {
    clearRouterFailureNotice();
    for (const u of unlisteners) u();
    unlisteners.length = 0;
    window.removeEventListener("blur", maybeNotifyPendingApprovals);
    document.removeEventListener("visibilitychange", onVisibilityHidden);
    notifiedApprovalIds.clear();
    chat.clearSendTimeout();
  }

  return destroyEvents;
}
