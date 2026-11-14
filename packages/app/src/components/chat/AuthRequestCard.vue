<script setup lang="ts">
// AuthRequestCard.vue — 工具授权内联审批卡（#10 路由模型：激活会话分支）
//
// 渲染激活会话的待处理授权请求（chat.activeConvAuthRequest），输入框上方
// 向上弹出的卡片（VSCode Claude Code 风格）——空间相邻、上下文天然清晰，
// 取代旧 ToolAuthDialog 的「全局单 modal」（后台会话的授权走 AuthNoticeStack）。
//
// #11 分层授权：允许前选范围档（仅此一次 / 此目录含子目录 / 此工具·本会话），
// 默认最小档；120s 倒计时与后端 wait_for_auth_response 的 TIMEOUT 同步，
// 到点后端自动取消并发 cancel 事件清条目（卡片随 v-if 消失）。
//
// 委派变体（2026-09-03 委托时预授权）：payload 带 agent_name 字段即委派授权
// （delegate_to_agent 建子会话前的信任决策点）——L1 显示「委派给 {agent}」、
// L2 任务摘要（title 全文 + 折叠展开）、L3 预授权档单选（逐次审批 / 命令免问），
// 后端忽略 scope 只看 delegation_grant。
import { ref, computed, watch, onMounted, onBeforeUnmount } from "vue";
import { Lock, ChevronRight } from "@lucide/vue";
import { useChatStore, TOOL_AUTH_TIMEOUT_MS } from "../../stores/chat";
import { formatJson } from "../../utils/format";
import { formatMmSs } from "../../utils/time";
import type { AuthScope } from "../../types";

const chat = useChatStore();

const entry = computed(() => chat.activeConvAuthRequest);
const req = computed(() => entry.value?.payload ?? null);
// union 判别（模板访问字段各自 narrowed，vue-tsc 不吃跨表达式窄化）：
// 工具授权（file_path/arguments 形状）| 委派授权（agent_name 形状）
const toolReq = computed(() => {
  const p = req.value;
  return p && !("agent_name" in p) ? p : null;
});
const delegationReq = computed(() => {
  const p = req.value;
  return p && "agent_name" in p ? p : null;
});
const requestPaths = computed(() => toolReq.value?.paths ?? []);
const hasMultiplePaths = computed(() => requestPaths.value.length > 1);
const showPathDetails = computed(() => hasMultiplePaths.value || requestPaths.value.some((p) => !!p.resolved_path));
const singlePath = computed(() => requestPaths.value[0]?.path || toolReq.value?.file_path || "");
const hasPath = computed(() => !!singlePath.value);
const directoryPath = computed(() => toolReq.value?.directory_path || null);

function pathLabel(key: string): string {
  if (key === "source") return "来源";
  if (key === "destination") return "目标";
  if (key === "dir") return "目录";
  return key === "path" || key === "file_path" ? "路径" : key;
}

// 批次④ 步骤 1：request_screen_session 特判为二键卡——批准即开屏幕共享通道，
// scope 档（仅此一次/此目录/此工具）对它无意义（后端忽略，once 兜底无害）。
const isChannelRequest = computed(() => toolReq.value?.tool_name === "request_screen_session");

// ---- 范围档选择（新请求到达时重置回最小档）+ 委派预授权档（逐次审批=默认；
// 命令免问=预授子会话 run_command 工具档）----
const scope = ref<AuthScope>("once");
const delegationGrant = ref<"none" | "commands">("none");
watch(
  () => req.value?.request_id,
  () => { scope.value = "once"; delegationGrant.value = "none"; },
);

// ---- 120s 倒计时（250ms 粒度驱动秒数 + 进度条）----
const now = ref(Date.now());
let timer: ReturnType<typeof setInterval> | null = null;
onMounted(() => {
  timer = setInterval(() => { now.value = Date.now(); }, 250);
});
onBeforeUnmount(() => { if (timer) clearInterval(timer); });

const remainingMs = computed(() =>
  entry.value ? TOOL_AUTH_TIMEOUT_MS - (now.value - entry.value.receivedAt) : 0,
);
const expired = computed(() => remainingMs.value <= 0);
const urgent = computed(() => remainingMs.value <= 20_000);
const remainingLabel = computed(() => formatMmSs(remainingMs.value / 1000));
const progressPct = computed(() =>
  Math.max(0, Math.min(100, (remainingMs.value / TOOL_AUTH_TIMEOUT_MS) * 100)),
);

const SCOPE_OPTIONS: Array<{ value: AuthScope; label: string }> = [
  { value: "once", label: "仅此一次" },
  { value: "this_dir", label: "此目录（含子目录）" },
  { value: "this_tool", label: "此工具（本会话）" },
  { value: "this_server", label: "此 Server（本会话）" },
];
/** 无路径（Confirm 级工具）无目录可言隐藏此目录档；非外部 server 工具无
 *  server 可信隐藏此 Server 档（2026-09-11 ③——payload.server_name 带出） */
const scopeOptions = computed(() => {
  let opts = SCOPE_OPTIONS;
  if (!hasPath.value || toolReq.value?.directory_path === null) opts = opts.filter((o) => o.value !== "this_dir");
  if (!toolReq.value?.server_name) opts = opts.filter((o) => o.value !== "this_server");
  return opts;
});
watch(scopeOptions, (options) => {
  if (!options.some((o) => o.value === scope.value)) scope.value = "once";
});

function allow() {
  if (!req.value || expired.value) return;
  // 委派授权：预授权档经 delegation_grant 透传（后端忽略 scope）；工具授权
  // 不产生 grant 字段
  const grant = delegationReq.value && delegationGrant.value === "commands"
    ? ("commands" as const)
    : undefined;
  void chat.respondToAuth(req.value.request_id, true, scope.value, grant);
}
function deny() {
  if (!req.value || expired.value) return;
  void chat.respondToAuth(req.value.request_id, false);
}
</script>

<template>
  <Transition name="auth-card">
    <div v-if="req" class="auth-card" role="alertdialog" aria-label="工具授权请求">
      <!-- 倒计时进度条：随剩余时间收缩，最后 20s 转警示色 -->
      <div class="auth-progress" :class="{ urgent }">
        <div class="auth-progress-fill" :class="{ urgent }" :style="{ width: progressPct + '%' }" />
      </div>

      <div class="auth-main">
        <!-- L1 工具/委派目标 + 倒计时（锁图标替代标题——上下文已在输入框上方） -->
        <div class="auth-line1">
          <Lock :size="14" class="auth-icon" aria-hidden="true" />
          <span v-if="toolReq" class="auth-tool-name">{{ toolReq.tool_name }}</span>
          <span v-else-if="delegationReq" class="auth-tool-name">委派给 {{ delegationReq.agent_name }}</span>
          <span class="auth-countdown" :class="{ urgent, expired }">
            {{ expired ? "已超时" : remainingLabel }}
          </span>
        </div>

        <!-- L2 工具授权：路径 + 原因（单行省略，全文走 title）+ server 来源标注
             （外部 server 工具——「此 Server」档信任的对象要让用户看见）+ 参数折叠；
             委派授权：任务摘要 + 全文折叠 -->
        <div v-if="toolReq && showPathDetails" class="auth-paths" aria-label="参与路径与授权状态">
          <div v-for="(p, index) in requestPaths" :key="`${p.key}-${index}`" class="auth-path-row">
            <span class="auth-path-label">{{ pathLabel(p.key) }}</span>
            <span class="auth-path-detail">
              <span class="auth-path-value" :title="p.path">{{ p.path }}</span>
              <span v-if="p.resolved_path" class="auth-resolved-path">
                <span class="auth-path-label">实际位置：</span>
                <span class="auth-path-value" :title="p.resolved_path">{{ p.resolved_path }}</span>
              </span>
            </span>
            <span class="auth-path-status" :class="{ pending: p.requires_approval }">{{ p.requires_approval ? "待授权" : "已授权" }}</span>
          </div>
        </div>
        <div v-if="toolReq" class="auth-line2">
          <span v-if="hasPath && !showPathDetails" class="auth-path" :title="singlePath">{{ singlePath }}</span>
          <span v-if="hasPath && !showPathDetails && toolReq.reason" class="auth-dot">·</span>
          <span v-if="toolReq.reason" class="auth-reason" :title="toolReq.reason">{{ toolReq.reason }}</span>
          <span v-if="toolReq.server_name" class="auth-path" title="此工具来自外部 MCP Server">Server: {{ toolReq.server_name }}</span>
          <details class="auth-args">
            <summary><ChevronRight :size="12" class="auth-args-chev" aria-hidden="true" />参数</summary>
            <pre class="auth-json">{{ formatJson(toolReq.arguments) }}</pre>
          </details>
        </div>
        <div v-else-if="delegationReq" class="auth-line2">
          <span class="auth-reason delegation-task" :title="delegationReq.task">{{ delegationReq.task }}</span>
          <details class="auth-args">
            <summary><ChevronRight :size="12" class="auth-args-chev" aria-hidden="true" />任务全文</summary>
            <pre class="auth-json">{{ delegationReq.task }}</pre>
          </details>
        </div>

        <!-- L3 范围档（选择作用于「允许」）+ 拒绝/允许，一行收束。
             通道请求卡无范围概念（批准 = 开通道）隐藏单选组、按钮改语义文案；
             委派卡换预授权档单选（后端忽略 scope 只看 delegation_grant） -->
        <div class="auth-line3">
          <div
            v-if="delegationReq"
            class="auth-scope-options"
            role="radiogroup"
            aria-label="子任务授权"
          >
            <button
              type="button"
              class="auth-scope-opt"
              :class="{ active: delegationGrant === 'none' }"
              role="radio"
              :aria-checked="delegationGrant === 'none'"
              :disabled="expired"
              @click="delegationGrant = 'none'"
            >
              逐次审批
            </button>
            <button
              type="button"
              class="auth-scope-opt"
              :class="{ active: delegationGrant === 'commands' }"
              role="radio"
              :aria-checked="delegationGrant === 'commands'"
              :disabled="expired"
              @click="delegationGrant = 'commands'"
            >
              命令免问
            </button>
          </div>
          <div v-else-if="!isChannelRequest" class="auth-scope-options" role="radiogroup" aria-label="允许范围">
            <button
              v-for="opt in scopeOptions"
              :key="opt.value"
              type="button"
              class="auth-scope-opt"
              :class="{ active: scope === opt.value }"
              role="radio"
              :aria-checked="scope === opt.value"
              :disabled="expired"
              :title="opt.value === 'this_dir' ? directoryPath ?? undefined : undefined"
              @click="scope = opt.value"
            >
              {{ opt.label }}
            </button>
          </div>
          <div class="auth-actions">
            <button class="auth-btn auth-btn-deny" :disabled="expired" @click="deny">拒绝</button>
            <button class="auth-btn auth-btn-allow" :disabled="expired" @click="allow">
              {{ delegationReq ? "批准委派" : isChannelRequest ? "开启屏幕共享" : "允许" }}
            </button>
          </div>
        </div>
        <p v-if="toolReq && !isChannelRequest && scope === 'this_dir' && directoryPath" class="auth-directory-hint">
          本会话仅记住此目录（含子目录）：<code>{{ directoryPath }}</code><template v-if="hasMultiplePaths">；其余路径仅批准本次操作。</template>
        </p>
      </div>
    </div>
  </Transition>
</template>

<style scoped>
.auth-card {
  position: relative;
  /* 宽度对齐输入框列（ChatInput .input-container max-width:800px + 居中）：
     审批卡悬在输入框正上方，横贯整个内容区（2K 宽屏尤甚）视觉割裂且压迫 */
  margin: 0 auto var(--ip-spacing-2);
  width: min(calc(100% - 48px), 800px);
  background: var(--ip-color-bg-elevated);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-lg);
  box-shadow: var(--ip-shadow-lg);
  flex-shrink: 0;
}

.auth-progress {
  height: 3px;
  background: var(--ip-color-bg-tertiary);
  /* 卡片不裁切（参数浮层要探出主体），顶角圆角由进度条自己收 */
  border-radius: var(--ip-radius-lg) var(--ip-radius-lg) 0 0;
}
.auth-progress-fill {
  height: 100%;
  background: var(--ip-primary-500);
  transition: width 0.25s linear;
}
.auth-progress-fill.urgent { background: var(--ip-danger-base); }

/* 紧凑三行布局（手测反馈：原竖排五行太高，输入框上方压迫感强） */
.auth-main {
  padding: var(--ip-spacing-2) var(--ip-spacing-3) var(--ip-spacing-2_5);
  display: flex;
  flex-direction: column;
  gap: var(--ip-spacing-1_5);
}

/* L1：锁图标 + 工具名（主信息）+ 倒计时（右缘） */
.auth-line1 {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-1_5);
  min-width: 0;
}
.auth-icon { color: var(--ip-primary-600); flex-shrink: 0; }
.auth-tool-name {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
  font-size: var(--ip-text-body-sm-size);
  font-weight: var(--ip-font-weight-semibold);
  color: var(--ip-primary-600);
}
.auth-countdown {
  flex-shrink: 0;
  font-size: var(--ip-text-caption-size);
  font-family: var(--ip-font-mono, monospace);
  color: var(--ip-color-text-tertiary);
  font-variant-numeric: tabular-nums;
}
.auth-countdown.urgent { color: var(--ip-danger-base); }
.auth-countdown.expired { color: var(--ip-danger-base); opacity: 0.7; }

/* L2：路径 + 原因一行（超长省略，title 承载全文）+ 参数折叠（默认收起） */
.auth-line2 {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-1_5);
  min-width: 0;
  font-size: var(--ip-text-caption-size);
}
.auth-path {
  min-width: 0;
  max-width: 45%;
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
  font-family: var(--ip-font-mono, monospace);
  color: var(--ip-color-text-secondary);
  background: var(--ip-color-bg-tertiary);
  padding: 1px var(--ip-spacing-1_5);
  border-radius: var(--ip-radius-sm);
}
.auth-dot { color: var(--ip-color-text-disabled); flex-shrink: 0; }
.auth-paths {
  display: flex;
  flex-direction: column;
  gap: var(--ip-spacing-1);
}
.auth-path-row {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr) auto;
  align-items: baseline;
  gap: var(--ip-spacing-2);
  font-size: var(--ip-text-caption-size);
}
.auth-path-label { color: var(--ip-color-text-tertiary); }
.auth-path-detail {
  display: flex;
  flex-direction: column;
  gap: var(--ip-spacing-1);
  min-width: 0;
}
.auth-resolved-path {
  display: flex;
  flex-wrap: wrap;
  gap: var(--ip-spacing-1);
}
.auth-path-value {
  font-family: var(--ip-font-mono);
  color: var(--ip-color-text-secondary);
  overflow-wrap: anywhere;
}
.auth-path-status { color: var(--ip-success-text); white-space: nowrap; }
.auth-path-status.pending { color: var(--ip-warning-text); }
.auth-directory-hint {
  margin: 0;
  font-size: var(--ip-text-caption-size);
  color: var(--ip-color-text-secondary);
  line-height: 1.5;
  overflow-wrap: anywhere;
}
.auth-directory-hint code { font-family: var(--ip-font-mono); }
.auth-reason {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
  color: var(--ip-color-text-secondary);
}
/* 委派任务摘要行：独占 L2（无路径并列），复用 auth-reason 视觉 */
.delegation-task { flex: 1; }
.auth-args {
  flex-shrink: 0;
  margin-left: auto;
}
.auth-args[open] {
  /* 展开时脱离行流，浮在下层（不撑高卡片主体） */
  position: absolute;
  right: 12px;
  top: 34px;
  z-index: var(--ip-z-badge);
  background: var(--ip-color-bg-elevated);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-md);
  box-shadow: var(--ip-shadow-md);
  padding: 4px var(--ip-spacing-2) var(--ip-spacing-2);
  max-width: 70%;
}
.auth-args summary {
  display: flex;
  align-items: center;
  gap: 4px;
  font-size: var(--ip-text-caption-size);
  color: var(--ip-color-text-tertiary);
  cursor: pointer;
  user-select: none;
  white-space: nowrap;
  list-style: none;
}
.auth-args summary .auth-args-chev { flex-shrink: 0; transition: transform var(--ip-duration-fast) var(--ip-ease-out); }
.auth-args[open] summary .auth-args-chev { transform: rotate(90deg); }
.auth-args summary:hover { color: var(--ip-color-text-secondary); }
.auth-json {
  font-size: var(--ip-text-caption-size);
  font-family: var(--ip-font-mono, monospace);
  white-space: pre-wrap;
  word-break: break-word;
  color: var(--ip-color-text-secondary);
  background: var(--ip-color-bg-tertiary);
  padding: var(--ip-spacing-1_5) var(--ip-spacing-2);
  border-radius: var(--ip-radius-sm);
  max-height: 160px;
  overflow-y: auto;
  margin: 4px 0 0;
  line-height: 1.4;
}

/* L3：范围档（作用于允许）+ 拒绝/允许 */
.auth-line3 {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-2);
  min-width: 0;
}
.auth-scope-options {
  display: flex;
  gap: 4px;
  flex: 1;
  min-width: 0;
  overflow-x: auto;
  scrollbar-width: none;
}
.auth-scope-opt {
  flex-shrink: 0;
  padding: 2px var(--ip-spacing-2_5);
  border-radius: var(--ip-radius-full, 999px);
  border: 1px solid var(--ip-color-border-default);
  background: var(--ip-color-bg-secondary);
  color: var(--ip-color-text-secondary);
  font-size: var(--ip-text-caption-size);
  cursor: pointer;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.auth-scope-opt:hover:not(:disabled) { border-color: var(--ip-primary-400); color: var(--ip-primary-600); }
.auth-scope-opt.active {
  background: var(--ip-primary-500);
  border-color: var(--ip-primary-500);
  color: var(--ip-color-text-on-primary);
}
.auth-scope-opt:disabled { opacity: 0.5; cursor: not-allowed; }

.auth-actions { display: flex; gap: var(--ip-spacing-1_5); flex-shrink: 0; }
.auth-btn {
  padding: 4px 14px;
  border-radius: var(--ip-radius-md);
  font-size: var(--ip-text-caption-size);
  font-weight: var(--ip-font-weight-medium);
  cursor: pointer;
  border: none;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.auth-btn:disabled { opacity: 0.5; cursor: not-allowed; }
.auth-btn-deny { background: var(--ip-color-bg-tertiary); color: var(--ip-color-text-secondary); }
.auth-btn-deny:hover:not(:disabled) { background: var(--ip-danger-bg); color: var(--ip-danger-base); }
.auth-btn-allow { background: var(--ip-primary-500); color: white; }
.auth-btn-allow:hover:not(:disabled) { opacity: 0.9; }

.auth-card-enter-active { transition: opacity 0.2s var(--ip-ease-out), transform 0.2s var(--ip-ease-out); }
.auth-card-leave-active { transition: opacity 0.15s ease-in, transform 0.15s ease-in; }
.auth-card-enter-from,
.auth-card-leave-to { opacity: 0; transform: translateY(10px); }
</style>
