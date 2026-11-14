<!--
  ChatInput — 聊天输入框 + 图片/文档附件 + 发送/停止按钮

  行为：
  - Enter 发送，Shift+Enter 换行
  - 附件（图片 / docx / xlsx / xls / pdf）：**一个按钮**选择 / 拖拽 / 粘贴，按扩展名分流
    → 图片走 base64 ContentBlock（image）；文档走后端 materialize 为 Text 块
    （office 是输入模态，LLM 读不了 OOXML 二进制；提取在后端 doc::try_extract）
  - 流式生成中按钮切换为「停止」+ 动画指示器
  - draftText 自动保存（切换会话不丢未发送内容）

  Props: 无（通过 chat store 读写）
  Emits: 无
-->
<script setup lang="ts">
import { computed, watch, nextTick, ref } from "vue";
import { Loader2, Shield, Zap } from "@lucide/vue";
import { useChatStore } from "../../stores/chat";
import { useAgentStore } from "../../stores/agent";
import { useProjectStore } from "../../stores/project";
import { shortCode } from "../../utils/refs";
import { phaseOf } from "../../utils/streamingPhase";
import { phaseLabel } from "../../utils/phaseMachine";
import { bridge } from "../../api/bridge";
import EntityAvatar from "../common/EntityAvatar.vue";
import BudgetPill from "./BudgetPill.vue";
import type { ContentBlock } from "../../types";

const chat = useChatStore();
const agentStore = useAgentStore();
const projectStore = useProjectStore();
const textareaRef = ref<HTMLTextAreaElement | null>(null);

// ===== 频道 v1：@ 点名通路（与 1v1 @ 引用共用触发/弹层骨架，语义独立）=====
// 频道 @ = 成员点名：不生成 reference 块、不注入快照——选中文本保留 `@名字 `
// （全体成员可见点名对象）；mentions 由 send 时从文本解析成 agent_id 列表
// （与后端成员侧 parse_agent_mentions 同构：最长前缀 + 重名歧义跳过）。
const isChannelConv = computed(() => chat.activeConversation?.kind === "channel");
const isRouterAudit = computed(() => chat.activeConversation?.kind === "router");
const channelArchived = computed(
  () => isChannelConv.value && chat.activeConversation?.archived_at != null,
);

const input = computed({
  get: () => chat.draftText,
  set: (v: string) => { chat.draftText = v; },
});

// 生成中阶段文案（0.9 阶段提示 → 批 3 升级）：权威相位（事件驱动状态机，
// 含审批/选择等待态）优先，phaseOf 推断兜底（旧事件/回放）——与气泡相位行
// /cursor-bar 同源（ChatMessages activePhaseLabel），输入区 hint 不再只显「思考中」。
const sendingPhase = computed(() => {
  const s = chat.streamOf(chat.activeConvId ?? "");
  if (s && s.sending) {
    if (s.routerActive && s.phase.phase !== "awaiting_approval" && s.phase.phase !== "awaiting_choice") return "协作任务进行中";
    return phaseLabel(s.phase);
  }
  return phaseOf({
    streamingText: chat.streamingText,
    streamingThinking: chat.streamingThinking,
    streamingToolCalls: chat.streamingToolCalls.values(),
    summarizing: chat.summarizing,
  });
});

// Steer 插话衔接态（§11 过渡提示的轻量版）：回合 A 被 abort 收尾（chat:done →
// sending=false）到回合 B 起跑之间存在 3s+ 静默窗（后端 CHAIN_HEAD_QUIET 聚合
// 连发）——此窗输入区不该长得跟真空闲一样（假信号：用户以为消息丢了/停了）。
// 判据 = 排队角标仍命中当前会话消息（messages 即当前会话列表，天然会话归属
// 守卫：切走不显、切回复显）；回合 B 起跑 sending=true 即让位生成中形态。
// ===== 会话级全自动选择器（migration 58，2026-09-29 用户定址输入框——参考
// Claude Code/Codex 的全允许选择）：两档循环切换（审批 ⇄ 全自动）。常驻于
// 发送钮左侧——生成中（发送+停止双按钮态）也在场：切换影响的是后续回合的
// 授权（registry 即时生效），本回合在途审批卡不受影响。
const modeSwitching = ref(false);
async function cycleApproveMode() {
  const conv = chat.activeConversation;
  if (!conv || modeSwitching.value) return;
  modeSwitching.value = true;
  try {
    await bridge.inbox.setAutoApprove(conv.id, !conv.auto_approve);
    await chat.loadConversations(); // 权威回读（单字段乐观翻转后回正）
  } catch (err) {
    console.warn("[chat-input] 切换全自动失败", err);
  } finally {
    modeSwitching.value = false;
  }
}

const steerPending = computed(
  () =>
    !chat.sending &&
    chat.queuedSteerIds.size > 0 &&
    chat.messages.some((m) => chat.queuedSteerIds.has(m.id)),
);
const steerConfigBlocked = computed(() => steerPending.value && chat.isConfigBlocked);

watch(() => chat.sending, (sending) => {
  if (!sending) nextTick(() => textareaRef.value?.focus());
});

function autoResize() {
  const el = textareaRef.value;
  if (!el) return;
  el.style.height = "auto";
  el.style.height = Math.min(el.scrollHeight, 200) + "px";
}

/** textarea 原生 input：自适应高度 + @ 引用触发检测。*/
function onInput() {
  autoResize();
  detectAtTrigger();
}

// ===== base64 编码（图片/文件共用）=====
// 分块转换避免主线程长阻塞（CHUNK=4096，从 O(n²) 次字符串拼接降为 ~n/4096 次）
function uint8ToBase64(uint8: Uint8Array): string {
  const CHUNK = 4096;
  const chunks: string[] = [];
  for (let i = 0; i < uint8.length; i += CHUNK) {
    chunks.push(String.fromCharCode(...uint8.subarray(i, i + CHUNK)));
  }
  return window.btoa(chunks.join(""));
}

function extOf(name: string): string {
  return name.split(".").pop()?.toLowerCase() ?? "";
}

// ===== 附件类型常量（图片 + 文档统一管理）=====
// 图片：base64 ContentBlock（image），前端直传；文档：后端 materialize 为 Text（doc::try_extract）。
const imageExts = ["png", "jpg", "jpeg", "gif", "webp"];
const docExts = ["docx", "xlsx", "xls", "pdf"]; // 与后端 infra::file_validation 对齐
const allowedTypes = ["image/png", "image/jpeg", "image/gif", "image/webp"];
const maxImageSize = 5 * 1024 * 1024; // 5MB
const maxImageCount = 20;
// 100MB：后端 materialize 对大文档分页（首页内联 + read_attachment_page），LLM 窗口非瓶颈；
// 此上限是前端 base64 编码内存折中（100MB≈133MB 字符串）。须与后端 file_validation MAX_FILE_SIZE 同步。
const maxFileSize = 100 * 1024 * 1024; // 100MB
const maxFileCount = 10;

/** 图片扩展名 → MIME（与 allowedTypes 对齐）*/
function extToMediaType(ext: string): string {
  switch (ext) {
    case "png": return "image/png";
    case "jpg": case "jpeg": return "image/jpeg";
    case "gif": return "image/gif";
    case "webp": return "image/webp";
    default: return "image/png";
  }
}

/** 附件被拒原因（pushAttachment 返回；true = 入队成功）。*/
type AttachReject = "empty" | "tooLarge" | "unsupported" | "tooMany";
type PushResult = true | AttachReject;

/** 拒绝原因 → 人读文案（聚合展示用）。*/
const REJECT_LABEL: Record<AttachReject, string> = {
  empty: "为空（0 字节）",
  tooLarge: "超过大小上限",
  unsupported: "格式不支持",
  tooMany: "超过数量上限",
};

/**
 * 推入一个已读字节流：图片 → pendingImages，文档 → pendingFiles。
 * 返回 `true` 表示入队成功，否则返回拒绝原因（0 字节 / 超大 / 格式不支持 / 超数量上限）。
 *
 * **0 字节拦截**（用户痛点）：0 字节文档会让后端提取失败进而拖死整条消息、0 字节图片
 * 会被 LLM 以 400 拒绝。在前端入口直接拦截，坏附件根本不进待发列表；后端另有软失败兜底。
 */
function pushAttachment(name: string, bytes: Uint8Array): PushResult {
  if (bytes.length === 0) return "empty";
  const ext = extOf(name);
  if (imageExts.includes(ext)) {
    const mediaType = extToMediaType(ext);
    if (!allowedTypes.includes(mediaType)) return "unsupported";
    if (bytes.length > maxImageSize) return "tooLarge";
    if (chat.pendingImages.length >= maxImageCount) return "tooMany";
    chat.pendingImages.push({ data: uint8ToBase64(bytes), mediaType, name });
    return true;
  }
  if (docExts.includes(ext)) {
    if (bytes.length > maxFileSize) return "tooLarge";
    if (chat.pendingFiles.length >= maxFileCount) return "tooMany";
    chat.pendingFiles.push({ name, data: uint8ToBase64(bytes), size: bytes.length });
    return true;
  }
  return "unsupported"; // 非图片/文档扩展名
}


/** 从浏览器 File 列表（拖拽/粘贴）批量加入附件，按扩展名分流图片/文档。*/
async function addAttachmentsFromFileList(fileList: File[]): Promise<void> {
  const fails: { name: string; reason: string }[] = [];
  for (const file of fileList) {
    try {
      const buf = new Uint8Array(await file.arrayBuffer());
      const r = pushAttachment(file.name, buf);
      if (r !== true) fails.push({ name: file.name, reason: REJECT_LABEL[r] });
    } catch (e) {
      console.error("读取附件失败:", e);
      fails.push({ name: file.name, reason: "读取失败" });
    }
  }
  reportAttachFails(fails);
}

function removeImage(index: number) {
  chat.pendingImages.splice(index, 1);
}
function removeFile(index: number) {
  chat.pendingFiles.splice(index, 1);
}

/** 字节数 → 人读尺寸 */
function formatSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

// ===== 附件拒绝反馈（无全局 toast；内联警告条）=====
// pushAttachment 的失败（0 字节 / 超大 / 格式不支持 / 超数量上限 / 读取失败）聚合一条警告，
// 6 秒后自动清除。逐个弹 toast 噪声大；一条汇总更克制。
const attachWarn = ref("");
let attachWarnTimer: ReturnType<typeof setTimeout> | null = null;
// ===== 附件选择：浏览器原生 input（macOS 免系统权限弹窗——用户亲手递文件的
// 一次性授权；与拖拽/粘贴同一条 File 通道，分流/校验零重复）=====
const attachInput = ref<HTMLInputElement | null>(null);
function onAttachFilesPicked(e: Event) {
  const input = e.target as HTMLInputElement;
  const files = Array.from(input.files ?? []);
  input.value = ""; // 同文件可重选
  if (files.length) void addAttachmentsFromFileList(files);
}

function reportAttachFails(fails: { name: string; reason: string }[]) {
  if (!fails.length) return;
  const lines = fails.map((f) => `• ${f.name}：${f.reason}`).join("\n");
  attachWarn.value = `以下附件未添加：\n${lines}`;
  if (attachWarnTimer) clearTimeout(attachWarnTimer);
  attachWarnTimer = setTimeout(() => {
    attachWarn.value = "";
    attachWarnTimer = null;
  }, 6000);
}

// 拖拽高亮状态
const dragOver = ref(false);
function onDragOver(e: DragEvent) {
  if (!e.dataTransfer?.types?.includes("Files")) return;
  e.preventDefault();
  dragOver.value = true;
}
function onDragLeave(e: DragEvent) {
  // 仅当离开容器本身时清除（避免在子元素间进出抖动）
  if (e.currentTarget === e.target) dragOver.value = false;
}
async function onDrop(e: DragEvent) {
  const files = e.dataTransfer?.files;
  if (!files?.length) return;
  e.preventDefault();
  dragOver.value = false;
  await addAttachmentsFromFileList(Array.from(files));
}
async function onPaste(e: ClipboardEvent) {
  const files = e.clipboardData?.files;
  if (!files?.length) return; // 纯文本粘贴放行默认行为
  e.preventDefault();
  await addAttachmentsFromFileList(Array.from(files));
}

// ===== @ 引用（会话 / agent / 消息）=====
// 触发：光标前最近的 `@`（其前是行首/空白/起点，其后到光标无空白）进入引用
// 模式，`@` 后文本作过滤 query。选中后删掉 `@query` 文本、push 引用 chip——
// 输入框保持纯文本，引用以 chip 徽章形态存在（可删，非裸文本）。
const atQuery = ref<string | null>(null); // null = 未激活

// 弹层首次打开时惰性拉项目列表（loaded 标志防重复）：会话候选要排除归档项目的
// 会话（侧栏不可见、项目页也已收起——@ 里再冒出来就是「已删内容未过滤」的观感）。
// 聊天页常驻时 projectStore 可能从未加载，这里兜底；拉到后 refOptions 自动重算。
watch(atQuery, (v) => { if (v !== null) void projectStore.load(); });

function detectAtTrigger() {
  const el = textareaRef.value;
  if (!el) return;
  const pos = el.selectionStart ?? 0;
  const before = el.value.slice(0, pos);
  const atIdx = before.lastIndexOf("@");
  if (atIdx === -1 || atQueryClosed(before, atIdx)) {
    atQuery.value = null;
    activeIdx.value = 0;
    return;
  }
  atQuery.value = before.slice(atIdx + 1);
}

/** @ 是否失效：前一个字符非空白（如邮箱 a@b），或 @ 到光标之间出现空白（词已结束）。*/
function atQueryClosed(before: string, atIdx: number): boolean {
  if (atIdx > 0 && !/\s/.test(before[atIdx - 1])) return true;
  return /\s/.test(before.slice(atIdx + 1));
}

/** 弹层候选（三段：会话 / Agent / 当前会话消息）。
 *  行布局（elementui 选择器风）：`名字 [id] …… 归属  类型`——
 *  名字主体在左（agent 的 id 等宽淡色跟后，可省略），归属（项目名/模型）
 *  与类型词（会话/Agent/消息/回答）靠右，类型词定宽贴右缘纵向对齐。*/
interface RefOption {
  kind: "conversation" | "agent" | "message" | "mention";
  targetId: string;
  display: string; // `名称#短码`（落库展示，后端失效降级也用它）
  label: string; // 名字（弹层主文本）
  idText?: string; // agent 的完整 id（跟名字后，等宽淡色，title 全显）
  owner?: string; // 归属（项目名 / 模型），右对齐淡色，超长省略
  kindText: string; // 类型词，右缘定宽对齐
  avatar?: string | null; // agent 头像图（EntityAvatar 两级链）
}

/** 会话标题：空 → 「会话」+ 短码（未命名会话显示 `会话#3357` 兜底）。*/
function convLabel(title: string): string {
  return title.trim() || "会话";
}

const SECTION_CAP = 5; // 每段最多展示条数（克制）
const MESSAGE_POOL = 20; // 消息段参与过滤的池（当前会话最近 N 条）

const refOptions = computed<RefOption[]>(() => {
  if (atQuery.value === null) return [];
  // 频道分支：候选 = 频道成员（点名路由；不含 reference 语义）。归档频道
  // 只读无发送，弹层不会出现（textarea disabled）。
  if (isChannelConv.value) {
    const q = atQuery.value.toLowerCase();
    const out: RefOption[] = [];
    for (const m of chat.channelView?.members ?? []) {
      if (q && !m.name.toLowerCase().includes(q)) continue;
      out.push({
        kind: "mention", targetId: m.agent_id,
        display: m.name, label: m.name,
        owner: m.role === "lead" ? "负责人" : undefined,
        kindText: "成员",
        avatar: agentStore.getById(m.agent_id)?.avatar ?? null,
      });
      if (out.length >= SECTION_CAP * 2) break;
    }
    return out;
  }
  const q = atQuery.value.toLowerCase();
  const match = (s: string) => !q || s.toLowerCase().includes(q);
  const out: RefOption[] = [];

  // 会话：排除委派子会话（侧栏不可见）、当前会话（其历史本就在上下文里）与
  // 归档项目的会话（用户已收起该项目，侧栏/项目页均不可见——@ 里出现即脏候选）。
  // 归属标注（项目名 / 散落）：候选是全量的，跨项目引用是功能，但来源
  // 必须看得见——否则跨项目会话在弹层里无法与当前上下文的会话区分。
  for (const c of chat.conversations) {
    if (c.kind === "delegation" || c.id === chat.activeConvId) continue;
    const proj = c.project_id ? projectStore.getById(c.project_id) : null;
    if (proj?.archived) continue;
    const label = convLabel(c.title);
    if (!match(label) && !match(c.title)) continue;
    const code = shortCode(c.id);
    out.push({
      kind: "conversation", targetId: c.id,
      display: `${label}#${code}`, label,
      // 归属未知（项目列表惰性加载未完成）时不瞎标「散落」，留空
      owner: proj ? proj.name : c.project_id ? undefined : "散落",
      kindText: "会话",
    });
    if (out.length >= SECTION_CAP) break;
  }
  const convCount = out.length;

  // Agent：身份卡语义（name + desc），与 delegate 权限零冲突；
  // id 显示在名字后（等宽淡色可省略）并参与模糊匹配（uuid 片段可粘贴搜索）
  // 候选基座 = visibleAgents（批 P1-1：ephemeral/router 不进 @ 引用候选）
  for (const a of agentStore.visibleAgents) {
    if (!match(a.name) && !match(a.id)) continue;
    const code = shortCode(a.id);
    out.push({
      kind: "agent", targetId: a.id,
      display: `${a.name}#${code}`, label: a.name,
      idText: a.id, owner: a.model, kindText: "Agent",
      avatar: a.avatar ?? null,
    });
    if (out.length - convCount >= SECTION_CAP) break;
  }
  const agentCount = out.length - convCount;

  // 消息：当前会话最近 N 条（倒序取池再正序展示），占位行（tool_result / 空内容）不参与
  const pool = chat.messages
    .filter((m) => m.content.trim() && (m.role === "user" || m.role === "assistant"))
    .slice(-MESSAGE_POOL)
    .reverse();
  for (const m of pool) {
    if (!match(m.content)) continue;
    const code = shortCode(m.id);
    const kindLabel = m.role === "assistant" ? "回答" : "消息";
    out.push({
      kind: "message", targetId: m.id,
      display: `${kindLabel}#${code}`,
      label: m.content.length > 60 ? m.content.slice(0, 60) + "…" : m.content,
      kindText: kindLabel,
    });
    if (out.length - convCount - agentCount >= SECTION_CAP) break;
  }
  return out;
});

const atActive = computed(() => atQuery.value !== null && refOptions.value.length > 0);
const activeIdx = ref(0);
watch(refOptions, () => { activeIdx.value = 0; });

/** 候选是否已在引用列表（弹层里直接可见「已引用」，不必点了才发现重复）。
 *  mention 无 chip 存储（文本即真相源），恒 false。*/
function isPending(opt: RefOption): boolean {
  if (opt.kind === "mention") return false;
  return chat.pendingRefs.some((r) => r.refKind === opt.kind && r.targetId === opt.targetId);
}

/** 高亮切片：query 命中段标 hit（大小写不敏感，与过滤同规则），模板渲染绿底标记。*/
function highlightParts(text: string, query: string | null): { t: string; hit: boolean }[] {
  const q = query?.trim().toLowerCase();
  if (!q) return [{ t: text, hit: false }];
  const lower = text.toLowerCase();
  const out: { t: string; hit: boolean }[] = [];
  let i = 0;
  while (i < text.length) {
    const idx = lower.indexOf(q, i);
    if (idx === -1) { out.push({ t: text.slice(i), hit: false }); break; }
    if (idx > i) out.push({ t: text.slice(i, idx), hit: false });
    out.push({ t: text.slice(idx, idx + q.length), hit: true });
    i = idx + q.length;
  }
  return out;
}

/** 选中候选：删掉 `@query` 文本 + push chip + 关弹层 + 焦点回输入框。
 *  重复选择（同 kind+target 已在 chip 条）不加，闪已有 chip 提示。*/
const flashRef = ref<string | null>(null);
let flashRefTimer: ReturnType<typeof setTimeout> | null = null;

function chooseRef(opt: RefOption) {
  // 频道点名分支：替换 `@query` → `@名字 `（文本保留点名可见），无 chip 无
  // reference 块；mentions 由 send 时从文本解析（单一真相源，删文本即取消点名）
  if (opt.kind === "mention") {
    const el = textareaRef.value;
    if (el) {
      const pos = el.selectionStart ?? 0;
      const atIdx = el.value.slice(0, pos).lastIndexOf("@");
      if (atIdx >= 0) {
        const next = el.value.slice(0, atIdx) + "@" + opt.label + " " + el.value.slice(pos);
        input.value = next;
        const caret = atIdx + opt.label.length + 2;
        nextTick(() => el.setSelectionRange(caret, caret));
      }
    }
    atQuery.value = null;
    activeIdx.value = 0;
    nextTick(() => textareaRef.value?.focus());
    return;
  }
  const el = textareaRef.value;
  if (el) {
    const pos = el.selectionStart ?? 0;
    const atIdx = el.value.slice(0, pos).lastIndexOf("@");
    if (atIdx >= 0) {
      const next = el.value.slice(0, atIdx) + el.value.slice(pos);
      input.value = next;
      nextTick(() => el.setSelectionRange(atIdx, atIdx));
    }
  }
  const added = chat.addPendingRef({ refKind: opt.kind, targetId: opt.targetId, display: opt.display });
  if (!added) {
    flashRef.value = opt.kind + ":" + opt.targetId;
    if (flashRefTimer) clearTimeout(flashRefTimer);
    flashRefTimer = setTimeout(() => { flashRef.value = null; flashRefTimer = null; }, 700);
  }
  atQuery.value = null;
  activeIdx.value = 0;
  nextTick(() => textareaRef.value?.focus());
}

function removeRef(index: number) {
  chat.pendingRefs.splice(index, 1);
}

/** @ 按钮：光标处插入 @ 并触发弹层（与手输 @ 同效果，提升可发现性）。
 *  光标前非空白且非起点时补一个空格，保证触发条件（@ 前行首/空白）成立。*/
async function insertAtTrigger() {
  const el = textareaRef.value;
  if (!el || chat.sending) return;
  const pos = el.selectionStart ?? el.value.length;
  const prev = el.value.slice(0, pos);
  const insert = pos > 0 && !/\s/.test(prev[prev.length - 1]) ? " @" : "@";
  input.value = prev + insert + el.value.slice(pos);
  await nextTick(); // v-model 同步到 DOM 后再定位光标
  const newPos = pos + insert.length;
  el.focus();
  el.setSelectionRange(newPos, newPos);
  autoResize();
  detectAtTrigger(); // 程序化改值不触发 @input，手动检测
}

// ===== 发送 =====

/** 频道用户消息的 @ 解析 → agent_id 列表（与后端成员侧 parse_agent_mentions
 *  同构：最长前缀精确匹配成员名 / email 防御 / 重名歧义跳过该位置 / 去重保序。
 *  成员资格与上限截断由后端 route_user_message 权威校验，此处只做忠实提取）。 */
function collectMentions(text: string): string[] {
  const members = chat.channelView?.members ?? [];
  if (members.length === 0) return [];
  const chars = Array.from(text);
  const out: string[] = [];
  for (let i = 0; i < chars.length; i++) {
    if (chars[i] !== "@") continue;
    if (i > 0 && /[\p{L}\p{N}_]/u.test(chars[i - 1])) continue; // xx@yy.com 防御
    const rest = chars.slice(i + 1).join("");
    let best: { id: string; len: number } | null = null;
    let ambiguous = false;
    for (const m of members) {
      if (!rest.startsWith(m.name)) continue;
      if (!best || m.name.length > best.len) { best = { id: m.agent_id, len: m.name.length }; ambiguous = false; }
      else if (m.name.length === best.len) ambiguous = true; // 重名同长 = 歧义不猜
    }
    if (best && !ambiguous && !out.includes(best.id)) out.push(best.id);
  }
  return out;
}

/** 发送可用性：输入/附件/引用任一非空。生成中插话（Steer 1v1 / C8 频道）同样
 *  可发送——「生成中」不再是发送的拦截条件，路由交由 store 的 sendMessage
 *  内部分支（Steer/频道/正常三路）。 */
const canSend = computed(() =>
  !isRouterAudit.value && (!!input.value.trim() ||
  chat.pendingImages.length > 0 ||
  chat.pendingFiles.length > 0 ||
  chat.pendingRefs.length > 0),
);

function send() {
  const originalText = input.value;
  const text = input.value.trim();
  if (!canSend.value || channelArchived.value) return;

  const blocks: ContentBlock[] = [];
  if (text) blocks.push({ type: "text", text });
  const mentions = isChannelConv.value ? collectMentions(input.value) : undefined;
  chat.draftText = "";
  chat.sendMessage(text, blocks, mentions, originalText);
  nextTick(() => {
    const el = textareaRef.value;
    if (el) el.style.height = "auto";
  });
}

function restoreBlockedInput() {
  if (!chat.restoreConfigDraft()) return;
  void nextTick(() => { autoResize(); textareaRef.value?.focus(); });
}

function handleKeydown(e: KeyboardEvent) {
  // IME 组合期防护（UI-A1）：拼音/五笔等输入法选词的 Enter/方向键不得触发
  // 发送或弹层导航。isComposing=true 表示组合进行中；keyCode 229 是旧式标记。
  if (e.isComposing || e.keyCode === 229) return;

  // @ 弹层键盘导航（激活时优先于发送）
  if (atActive.value) {
    if (e.key === "ArrowDown") {
      e.preventDefault();
      activeIdx.value = (activeIdx.value + 1) % refOptions.value.length;
      return;
    }
    if (e.key === "ArrowUp") {
      e.preventDefault();
      activeIdx.value = (activeIdx.value - 1 + refOptions.value.length) % refOptions.value.length;
      return;
    }
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      chooseRef(refOptions.value[activeIdx.value]);
      return;
    }
    if (e.key === "Escape") {
      e.preventDefault();
      atQuery.value = null; // @弹层是输入框内联浮层，恒处焦点上下文，直接关闭（无需入栈）
      return;
    }
  }
  // Enter 发送；Cmd/Ctrl+Enter 备选发送（mac 肌肉记忆，UI-E1）
  if ((e.key === "Enter" && !e.shiftKey) || ((e.metaKey || e.ctrlKey) && e.key === "Enter")) {
    e.preventDefault();
    send();
  }
  // U6: 防止 Backspace 在只读/禁用状态下触发浏览器后退
  if (e.key === "Backspace" && (e.target as HTMLTextAreaElement)?.disabled) {
    e.preventDefault();
  }
}
</script>

<template>
  <div class="input-area">
    <p v-if="isRouterAudit" class="router-audit-readonly">Router 系统审计记录只读。可浏览历史与轨迹；任务请到项目协作提交。</p>
    <div v-else class="input-container">
      <div v-if="chat.configBlockedDraftCount" class="config-recovery" role="status">
        <span>{{ chat.configBlockedDraftCount }} 条未发送内容已保留。{{ chat.canRestoreConfigDraft ? '可恢复文字与附件，修复配置后再发送。' : '先处理当前输入，再恢复未发送内容。' }}</span>
        <button type="button" :disabled="!chat.canRestoreConfigDraft" @click="restoreBlockedInput">恢复输入</button>
      </div>
      <!-- 图片预览 -->
      <div v-if="chat.pendingImages.length > 0" class="preview-strip">
        <div v-for="(img, idx) in chat.pendingImages" :key="idx" class="preview-item">
          <img :src="`data:${img.mediaType};base64,${img.data}`" class="preview-thumb" />
          <button class="preview-remove" @click="removeImage(idx)">
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18" /><line x1="6" y1="6" x2="18" y2="18" /></svg>
          </button>
        </div>
      </div>

      <!-- 文件附件预览 -->
      <div v-if="chat.pendingFiles.length > 0" class="file-strip">
        <div v-for="(f, idx) in chat.pendingFiles" :key="idx" class="file-chip">
          <svg class="file-chip-icon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" /><polyline points="14 2 14 8 20 8" /></svg>
          <span class="file-chip-name" :title="f.name">{{ f.name }}</span>
          <span class="file-chip-size">{{ formatSize(f.size) }}</span>
          <button class="file-chip-remove" title="移除" @click="removeFile(idx)">
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18" /><line x1="6" y1="6" x2="18" y2="18" /></svg>
          </button>
        </div>
      </div>

      <!-- @ 引用 chip 条（复用 file-chip 视觉） -->
      <div v-if="chat.pendingRefs.length > 0" class="file-strip">
        <div v-for="(r, idx) in chat.pendingRefs" :key="r.refKind + ':' + r.targetId" class="file-chip ref-chip" :class="{ 'ref-flash': flashRef === r.refKind + ':' + r.targetId }" :data-ref-kind="r.refKind">
          <svg class="file-chip-icon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71" /><path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71" /></svg>
          <span class="file-chip-name" :title="r.display">{{ r.display }}</span>
          <button class="file-chip-remove" title="移除" @click="removeRef(idx)">
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18" /><line x1="6" y1="6" x2="18" y2="18" /></svg>
          </button>
        </div>
      </div>

      <div class="input-wrapper" :class="{ 'is-sending': chat.sending || (steerPending && !steerConfigBlocked), 'drag-over': dragOver }" @dragover="onDragOver" @dragleave="onDragLeave" @drop="onDrop">
        <!-- @ 引用弹层（输入框上方；mousedown.prevent 保证点选不丢 textarea 焦点） -->
        <div v-if="atActive" class="at-popover">
          <button
            v-for="(opt, i) in refOptions"
            :key="opt.kind + ':' + opt.targetId"
            class="at-option"
            :class="{ active: i === activeIdx, selected: isPending(opt) }"
            type="button"
            @mousedown.prevent
            @click="chooseRef(opt)"
            @mousemove="activeIdx = i"
          >
            <EntityAvatar
              v-if="opt.kind === 'agent'"
              class="at-option-avatar"
              :name="opt.label"
              :image="opt.avatar ?? null"
              size="sm"
            />
            <span class="at-option-label" :title="opt.label">
              <template v-for="(p, pi) in highlightParts(opt.label, atQuery)" :key="pi">
                <span v-if="p.hit" class="at-hit">{{ p.t }}</span><template v-else>{{ p.t }}</template>
              </template>
            </span>
            <span v-if="opt.idText" class="at-option-id" :title="opt.idText">
              <template v-for="(p, pi) in highlightParts(opt.idText, atQuery)" :key="pi">
                <span v-if="p.hit" class="at-hit">{{ p.t }}</span><template v-else>{{ p.t }}</template>
              </template>
            </span>
            <span class="at-option-right">
              <span v-if="opt.owner" class="at-option-owner" :title="opt.owner">{{ opt.owner }}</span>
              <span class="at-option-kind">{{ opt.kindText }}</span>
            </span>
          </button>
        </div>
        <input
          ref="attachInput"
          type="file"
          multiple
          :accept="[...imageExts, ...docExts].map((e) => '.' + e).join(',')"
          class="attach-file-input"
          @change="onAttachFilesPicked"
        />
        <div class="input-row">
          <!-- UI-A2：生成中不再整体禁用——允许预写下一条（draft 自动保存已就位），
               发送由 send() 内 chat.sending 守卫拦截；IME/Enter 逻辑不受影响 -->
          <textarea
            ref="textareaRef"
            v-model="input"
            class="chat-textarea"
            :placeholder="channelArchived ? '项目协作已归档，记录只读保留' : isChannelConv ? '描述你要完成的任务…（可拖拽/粘贴附件）' : '输入消息…（可拖拽/粘贴附件）'"
            :disabled="channelArchived"
            rows="1"
            @keydown="handleKeydown"
            @input="onInput"
            @paste="onPaste"
            @blur="atQuery = null"
          />
        </div>
        <!-- 底部工具栏（输入框内）：附件/引用在左 · 快捷键提示居中 · 发送/停止
             最右（比工具按钮大一圈，主操作视觉权重）——输入区因此全宽，
             右上不再为发送按钮留位 -->
        <div class="input-footer">
          <button class="btn-img" :disabled="chat.sending || channelArchived" title="添加附件（图片 / docx / xlsx / xls / pdf）" @click="attachInput?.click()">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21.44 11.05l-9.19 9.19a6 6 0 0 1-8.49-8.49l9.19-9.19a4 4 0 0 1 5.66 5.66l-9.2 9.19a2 2 0 0 1-2.83-2.83l8.49-8.48" /></svg>
          </button>
          <button class="btn-img btn-at" :disabled="chat.sending || channelArchived" :title="isChannelConv ? '点名成员（@ 成员直通）' : '引用（@ 会话 / Agent / 消息）'" @click="insertAtTrigger">
            <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="4" /><path d="M16 8v5a3 3 0 0 0 6 0v-1a10 10 0 1 0-4 8" /></svg>
          </button>
          <!-- 中间位：预算 HUD（2026-08-22 拍板入栏）——有预算数据即占中，快捷键
               提示让位（Enter 发送是肌肉记忆级常识，预算是回合活状态更值得常驻） -->
          <span v-if="chat.budget" class="input-hint budget-hint">
            <BudgetPill :budget="chat.budget" />
          </span>
          <!-- steerPending 优先于一切空闲文案：插话排队中（静默窗内）不显真空闲 -->
          <span v-else class="input-hint">
            <template v-if="steerConfigBlocked">配置修复后可继续处理插话</template>
            <template v-else-if="steerPending"><Loader2 :size="12" class="spin" />插话排队中，即将继续…</template>
            <template v-else>{{ channelArchived ? "项目协作已归档" : isChannelConv ? (chat.sending ? sendingPhase : "提交任务 · 可 @ 指定成员") : chat.sending ? sendingPhase : "Enter 发送 · Shift+Enter 换行" }}</template>
          </span>
          <!-- 全自动选择器（用户定址 2026-09-29）：发送钮左侧常驻——两档循环，
               生成中双按钮态同样在场（影响后续回合授权） -->
          <button
            class="approve-mode"
            :class="{ auto: chat.activeConversation?.auto_approve }"
            :disabled="modeSwitching || !chat.activeConversation"
            :title="chat.activeConversation?.auto_approve
              ? '全自动已开启：工具调用免审批（委派与临时工作者同权，含宽工具面；屏幕共享除外）。点击切回逐次审批'
              : '点击开启全自动：本会话工具调用免审批（含委派与临时工作者；屏幕共享除外）'"
            @click="cycleApproveMode"
          >
            <component :is="chat.activeConversation?.auto_approve ? Zap : Shield" :size="13" />
            <span>{{ chat.activeConversation?.auto_approve ? "全自动" : "审批" }}</span>
          </button>
          <div class="btn-group" :class="{ 'is-steering': chat.sending }">
            <button class="btn-send" :class="{ active: canSend }" :disabled="channelArchived || !canSend" title="发送 (Enter)" @click="send">
              <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <line x1="22" y1="2" x2="11" y2="13" /><polygon points="22 2 15 22 11 13 2 9 22 2" />
              </svg>
            </button>
            <button v-if="chat.sending" class="btn-stop" title="停止生成" @click="chat.stopGeneration()">
              <svg width="15" height="15" viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="6" width="12" height="12" rx="2" /></svg>
            </button>
          </div>
        </div>
      </div>
      <p v-if="attachWarn" class="attach-warn">{{ attachWarn }}</p>
    </div>
  </div>
</template>

<style scoped>
.router-audit-readonly {
  margin: 0;
  padding: var(--ip-spacing-2) var(--ip-spacing-3);
  color: var(--ip-color-text-secondary);
  font-size: var(--ip-text-body-sm-size);
  text-align: center;
}
.config-recovery {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--ip-spacing-2);
  padding: var(--ip-spacing-2) 0;
  font-size: var(--ip-text-caption-size);
  color: var(--ip-warning-text);
}
.config-recovery button {
  flex-shrink: 0;
  border: none;
  background: transparent;
  color: inherit;
  font: inherit;
  text-decoration: underline;
  cursor: pointer;
}
.config-recovery button:disabled { opacity: 0.55; cursor: default; }
/* 无上边线（2026-09-01 用户拍板）：与消息区的分隔改由内容底缘渐隐承担
   （见 ChatMessages .messages-wrap::after），比横线柔和 */
.input-area { flex-shrink:0; padding:var(--ip-spacing-4) var(--ip-spacing-6) var(--ip-spacing-6); }
.input-container { max-width:800px; margin:0 auto; display:flex; flex-direction:column; gap: var(--ip-spacing-2); }

/* ===== 图片预览条 ===== */
.preview-strip { display:flex; gap: var(--ip-spacing-2); flex-wrap:wrap; }
.preview-item { position:relative; width:72px; height:72px; border-radius:var(--ip-radius-lg); overflow:hidden; border:1px solid var(--ip-color-border-default); }
.preview-thumb { width:100%; height:100%; object-fit:cover; }
.preview-remove { position:absolute; top:2px; right:2px; width:20px; height:20px; border-radius:50%; background:rgba(0,0,0,0.5); color:white; border:none; cursor:pointer; display:flex; align-items:center; justify-content:center; opacity:0; transition:opacity var(--ip-duration-fast) var(--ip-ease-out); }
.preview-item:hover .preview-remove { opacity:1; }

/* ===== 文件附件预览条 ===== */
.file-strip { display:flex; gap:var(--ip-spacing-1_5); flex-wrap:wrap; }
.file-chip { display:flex; align-items:center; gap:var(--ip-spacing-1_5); max-width:240px; padding:4px var(--ip-spacing-2); border-radius:var(--ip-radius-md); background-color:var(--ip-color-bg-tertiary); border:1px solid var(--ip-color-border-default); color:var(--ip-color-text-secondary); font-size:var(--ip-text-caption-size); }
.file-chip-icon { flex-shrink:0; color:var(--ip-primary-600); }
.file-chip-name { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }
.file-chip-size { flex-shrink:0; color:var(--ip-color-text-disabled); font-size: var(--ip-text-micro-size); }
.file-chip-remove { flex-shrink:0; display:flex; align-items:center; justify-content:center; width:16px; height:16px; border-radius:50%; border:none; background:transparent; color:var(--ip-color-text-disabled); cursor:pointer; transition:all var(--ip-duration-fast) var(--ip-ease-out); }
.file-chip-remove:hover { background-color:var(--ip-color-bg-hover); color:var(--ip-danger-base); }

/* 视觉隐藏而非 display:none——WKWebView 某些版本对 display:none 的 input
 * 调 .click() 静默不弹选择器（真机症状"点击没反应"）；保持可渲染即可靠。 */
.attach-file-input {
  position: absolute;
  width: 1px;
  height: 1px;
  opacity: 0;
  overflow: hidden;
  pointer-events: none;
}
.input-wrapper { position:relative; display:flex; flex-direction:column; background-color:var(--ip-color-bg-input); border:1px solid var(--ip-color-border-default); border-radius:12px; transition:border-color var(--ip-duration-base) var(--ip-ease-out),box-shadow var(--ip-duration-base) var(--ip-ease-out); }

/* ===== @ 引用弹层（输入框上方） ===== */
.at-popover { position:absolute; left:8px; right:8px; bottom:calc(100% + 6px); z-index: var(--ip-z-raised); max-height:280px; overflow-y:auto; background-color:var(--ip-color-bg-primary); border:1px solid var(--ip-color-border-default); border-radius:var(--ip-radius-md); box-shadow:0 4px 16px rgba(0,0,0,0.12); padding:4px; }
.at-option { display:flex; align-items:center; gap: var(--ip-spacing-2); width:100%; padding:7px var(--ip-spacing-2_5); border:none; border-radius:var(--ip-radius-sm); background:transparent; cursor:pointer; text-align:left; }
/* agent 候选头像（sm=20px，EntityAvatar 三级链；会话/消息候选无头像） */
.at-option-avatar { flex-shrink: 0; }
.at-option.active { background-color:var(--ip-color-bg-hover); }
/* 已在引用列表：整行状态（elementui 选择器选中风）——柔和绿底 + 名字主色，
 * 不加 tag/勾等额外元素（行内文本已密，选中态靠底色与字色一眼可辨） */
.at-option.selected { background-color:var(--ip-color-primary-soft-bg); }
.at-option.selected .at-option-label { color:var(--ip-primary-600); }
.at-option-label { flex:0 1 auto; min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; font-size:var(--ip-text-body-sm-size); color:var(--ip-color-text-primary); }
/* agent id：名字后的等宽淡色尾随（完整 id 放 title，挤压时省略） */
.at-option-id { flex:0 1 auto; min-width:0; overflow:hidden; text-overflow:ellipsis; white-space:nowrap; font-size: var(--ip-text-micro-size); color:var(--ip-color-text-disabled); font-family:var(--ip-font-mono, monospace); }
/* 右侧组：归属（项目名/模型，超长省略）+ 类型词定宽贴右缘，跨行纵向对齐 */
.at-option-right { margin-left:auto; display:flex; align-items:center; gap: var(--ip-spacing-2); flex:0 1 auto; min-width:0; justify-content:flex-end; }
.at-option-owner { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; font-size: var(--ip-text-micro-size); color:var(--ip-color-text-disabled); }
.at-option-kind { flex-shrink:0; width:3.5em; text-align:right; font-size: var(--ip-text-micro-size); color:var(--ip-color-text-disabled); }
/* 匹配高亮：浅绿底 + tint 文字（主色 tint 约定，不用原生 mark 黄底） */
.at-hit { background:var(--ip-color-primary-tint-bg); color:var(--ip-color-primary-tint-text); border-radius:2px; padding:0 1px; }

/* @ 引用 chip：按 ref_kind 微调图标色（会话=主色 / agent=紫 / 消息=中性） */
.ref-chip[data-ref-kind="agent"] .file-chip-icon { color:var(--ip-accent-agent); }
.ref-chip[data-ref-kind="message"] .file-chip-icon { color:var(--ip-color-text-secondary); }
/* 重复选择时闪已有 chip（一次脉冲提示「已在引用列表」） */
.ref-flash { animation: ref-chip-flash 0.7s var(--ip-ease-out); }
@keyframes ref-chip-flash {
  0%, 100% { background-color:var(--ip-color-bg-tertiary); }
  40% { background-color:var(--ip-primary-50, var(--ip-primary-100)); border-color:var(--ip-primary-400, var(--ip-primary-600)); }
}
/* 输入区全宽（右上不再为发送按钮留位）；四周到边框统一留呼吸间隙 */
.input-row { display:flex; align-items:flex-start; padding:var(--ip-spacing-3) var(--ip-spacing-3) 0; }
.input-wrapper:focus-within { border-color:var(--ip-color-border-focus); box-shadow:0 0 0 3px rgba(var(--ip-primary-500-rgb), 0.12); }
.input-wrapper.is-sending { border-color:var(--ip-primary-400); box-shadow:0 0 0 3px rgba(var(--ip-primary-500-rgb), 0.08); }
.input-wrapper.drag-over { border-color:var(--ip-primary-500); box-shadow:0 0 0 3px rgba(var(--ip-primary-500-rgb), 0.18); background-color:var(--ip-primary-50); }

/* 底部工具栏：附件/引用（24px）… 提示居中 … 发送（32px，大一圈）。
   底边对齐（flex-end）：大小混排的按钮行底边齐平更稳，居中会让 24px
   小按钮悬在大按钮半腰 */
.input-footer { display:flex; align-items:flex-end; gap:var(--ip-spacing-1_5); padding:4px var(--ip-spacing-3) 7px; }
.btn-img { display:flex; align-items:center; justify-content:center; width:24px; height:24px; border-radius:var(--ip-radius-md); border:none; background:transparent; color:var(--ip-color-text-tertiary); cursor:pointer; transition:all var(--ip-duration-fast) var(--ip-ease-out); }
.btn-img:hover { background-color:var(--ip-color-bg-tertiary); color:var(--ip-primary-600); }
.btn-img:disabled { opacity:0.35; cursor:not-allowed; }

.chat-textarea { flex:1; border:none; outline:none; background:transparent; resize:none; font-size:var(--ip-text-body-size); line-height:1.5; color:var(--ip-color-text-primary); max-height:200px; min-height:22px; padding:0; overflow-y:auto; }
.chat-textarea::placeholder { color:var(--ip-color-text-placeholder); }
.chat-textarea:disabled { opacity:0.35; cursor:not-allowed; }

.approve-mode { display:inline-flex; align-items:center; gap:4px; height:26px; padding:0 var(--ip-spacing-2); margin-right:var(--ip-spacing-1); flex-shrink:0; border:1px solid var(--ip-color-border-default); border-radius:var(--ip-radius-full); background:transparent; color:var(--ip-color-text-secondary); font:inherit; font-size:var(--ip-text-micro-size); cursor:pointer; white-space:nowrap; transition:all var(--ip-duration-fast) var(--ip-ease-out); }
.approve-mode:hover { background-color:var(--ip-color-bg-tertiary); }
.approve-mode.auto { color:var(--ip-warning-text); border-color:var(--ip-warning-border, var(--ip-warning-text)); }
.approve-mode:disabled { opacity:0.5; cursor:not-allowed; }
.btn-group { position:relative; width:32px; height:32px; flex-shrink:0; }
/* 生成中双按钮并存（Steer/C8 插话）：发送在右（主操作位不变）、停止在左（临时附加），
   组宽 32→68（32 + 4 间距 + 32）——发送按钮不再被停止按钮替换 */
.btn-group.is-steering { width:68px; }
.btn-send { position:absolute; inset:0; display:flex; align-items:center; justify-content:center; border-radius:var(--ip-radius-md); background-color:var(--ip-color-bg-tertiary); color:var(--ip-color-text-disabled); border:none; cursor:pointer; transition:all var(--ip-duration-fast) var(--ip-ease-out); }
.btn-send.active { background-color:var(--ip-color-bg-user-bubble); color:white; }
.btn-send.active:hover { opacity:0.9; transform:scale(1.05); }
.btn-send.active:active { transform:scale(0.95); }
.btn-group.is-steering .btn-send { left:36px; }
.btn-stop { position:absolute; inset:0; display:flex; align-items:center; justify-content:center; border-radius:var(--ip-radius-md); background-color:var(--ip-danger-base); color:white; border:none; cursor:pointer; transition:all var(--ip-duration-fast) var(--ip-ease-out); animation:stop-enter 0.2s ease-out; }
.btn-group.is-steering .btn-stop { right:36px; }
.btn-stop:hover { opacity:0.9; }
@keyframes stop-enter { from { opacity:0; transform:scale(0.85); } to { opacity:1; transform:scale(1); } }
/* 快捷键提示：占据左右按钮之间的剩余空间并居中（输入框内部的轻脚注） */
.input-hint { flex:1; min-width:0; font-size: var(--ip-text-micro-size); color:var(--ip-color-text-disabled); text-align:center; white-space:nowrap; overflow:hidden; text-overflow:ellipsis; }
/* Steer 衔接态：hint 行内 spinner（lucide 进文本流须显式 inline-block——
   base.css 全局 svg display:block reset 陷阱）+ 旋转动画与 reduced-motion 降级 */
.input-hint :deep(.spin) { display:inline-block; vertical-align:-2px; margin-right:4px; }
.spin { animation: rotate-cw 1s linear infinite; }
@media (prefers-reduced-motion: reduce) { .spin { animation: none; } }
@keyframes rotate-cw { from { transform: rotate(0deg); } to { transform: rotate(360deg); } }
.attach-warn { font-size:var(--ip-text-caption-size); line-height:1.5; white-space:pre-line; color:var(--ip-danger-base); text-align:center; margin:0; }
/* 预算 HUD 占据 footer 中间位（复用 input-hint 的 flex:1 居中槽）：HUD 自身
   inline-flex，外套一层做居中排布 */
.budget-hint { display:flex; justify-content:center; align-items:center; }
</style>
