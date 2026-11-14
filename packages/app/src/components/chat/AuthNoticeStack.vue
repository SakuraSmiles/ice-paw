<script setup lang="ts">
// AuthNoticeStack.vue — 后台会话授权通知栈（#10 路由模型：后台分支）
//
// 渲染「非激活会话」的待处理授权请求（chat.backgroundAuthRequests）——
// 用户在别的会话/别的页面时，右下角全局通知栈弹出，每条带**会话身份**
// （会话标题 + 工具/路径摘要），可直接允许（本次）/拒绝，或点击跳回
// 该会话用内联卡选完整范围档。取代旧 ToolAuthDialog 的「后台也全局弹
// modal」混淆源。挂载在 AppLayout（全局，所有页面可见）。
import { ref, onMounted, onBeforeUnmount } from "vue";
import { useRouter } from "vue-router";
import { Lock, ListChecks } from "@lucide/vue";
import { useChatStore, TOOL_AUTH_TIMEOUT_MS } from "../../stores/chat";
import { formatMmSs } from "../../utils/time";
import type {
  DelegationAuthRequestPayload,
  ToolAuthRequestPayload,
} from "../../types";

const chat = useChatStore();
const router = useRouter();

/** 会话身份：标题查会话列表（无则兜底文案）*/
function convTitle(convId: string): string {
  return chat.conversations.find((c) => c.id === convId)?.title ?? "后台会话";
}

// ---- 120s 倒计时（单一定时器驱动全部通知的秒数显示）----
const now = ref(Date.now());
let timer: ReturnType<typeof setInterval> | null = null;
onMounted(() => {
  timer = setInterval(() => { now.value = Date.now(); }, 500);
});
onBeforeUnmount(() => { if (timer) clearInterval(timer); });

function remainingLabel(receivedAt: number): string {
  return formatMmSs((TOOL_AUTH_TIMEOUT_MS - (now.value - receivedAt)) / 1000);
}
function urgent(receivedAt: number): boolean {
  return TOOL_AUTH_TIMEOUT_MS - (now.value - receivedAt) <= 20_000;
}

function allowOnce(requestId: string) {
  // 通知上不猜意图：委派授权的「允许」= 逐次审批档（结构化预授权档选择
  // 只在应用内卡片——与系统 toast 批准按钮同语义）
  void chat.respondToAuth(requestId, true, "once");
}
function deny(requestId: string) {
  void chat.respondToAuth(requestId, false);
}
/** 点击通知主体 → 跳回该会话（切 activeConv 后请求转入内联卡，可选完整档）*/
function jumpTo(convId: string) {
  void router.push({ name: "Home" });
  chat.selectConversation(convId);
}
/** union 判别（类型守卫，模板 v-if 窄化用）：payload 带 agent_name = 委派授权 */
function isDelegation(
  payload: ToolAuthRequestPayload | DelegationAuthRequestPayload,
): payload is DelegationAuthRequestPayload {
  return "agent_name" in payload;
}

function pathLabel(key: string): string {
  if (key === "source") return "来源";
  if (key === "destination") return "目标";
  if (key === "dir") return "目录";
  return key === "path" || key === "file_path" ? "路径" : key;
}

function showPathDetails(payload: ToolAuthRequestPayload): boolean {
  const paths = payload.paths ?? [];
  return paths.length > 1 || paths.some((p) => !!p.resolved_path);
}

/** 后台会话的用户选择跳过（dismissed——agent 收「自行决策并说明」） */
function dismissAsk(requestId: string) {
  void chat.respondToAsk(requestId, "dismissed");
}
</script>

<template>
  <div
    v-if="chat.backgroundAuthRequests.length > 0 || chat.backgroundAskRequests.length > 0"
    class="auth-notice-stack"
    aria-live="polite"
  >
    <TransitionGroup name="auth-notice">
      <div
        v-for="[convId, entry] in chat.backgroundAuthRequests"
        :key="entry.payload.request_id"
        class="auth-notice"
        role="alert"
      >
        <div class="notice-head">
          <Lock :size="14" class="notice-icon" aria-hidden="true" />
          <span class="notice-conv" :title="convTitle(convId)">{{ convTitle(convId) }}</span>
          <span class="notice-countdown" :class="{ urgent: urgent(entry.receivedAt) }">
            {{ remainingLabel(entry.receivedAt) }}
          </span>
        </div>
        <button class="notice-body" type="button" @click="jumpTo(convId)">
          <!-- 委派授权条目（agent_name 判别）标题带目标 agent；工具授权显示工具名 -->
          <div v-if="isDelegation(entry.payload)" class="notice-tool">
            委派给 {{ entry.payload.agent_name }}
          </div>
          <div v-else class="notice-tool">{{ entry.payload.tool_name }} 请求授权</div>
          <template v-if="!isDelegation(entry.payload)">
            <div v-if="showPathDetails(entry.payload)" class="notice-paths" aria-label="参与路径与授权状态">
              <div v-for="(p, index) in entry.payload.paths" :key="`${p.key}-${index}`" class="notice-path-row">
                <span class="notice-path-label">{{ pathLabel(p.key) }}</span>
                <span class="notice-path-detail">
                  <span class="notice-path-value" :title="p.path">{{ p.path }}</span>
                  <span v-if="p.resolved_path" class="notice-resolved-path">
                    <span class="notice-path-label">实际位置：</span>
                    <span class="notice-path-value" :title="p.resolved_path">{{ p.resolved_path }}</span>
                  </span>
                </span>
                <span class="notice-path-status" :class="{ pending: p.requires_approval }">{{ p.requires_approval ? "待授权" : "已授权" }}</span>
              </div>
            </div>
            <div v-else-if="entry.payload.file_path || entry.payload.paths?.[0]?.path" class="notice-path">
              {{ entry.payload.paths?.[0]?.path || entry.payload.file_path }}
            </div>
          </template>
          <div class="notice-hint">点击查看详情 · 跳转会话</div>
        </button>
        <div class="notice-actions">
          <button class="notice-btn notice-btn-deny" type="button" @click="deny(entry.payload.request_id)">拒绝</button>
          <button class="notice-btn notice-btn-allow" type="button" @click="allowOnce(entry.payload.request_id)">允许（本次）</button>
        </div>
      </div>
      <!-- 后台会话的用户选择（ask_user）：无倒计时（常驻等待）；作答需回会话
           点内联卡（通知装不下选项），此处给跳过 + 跳转 -->
      <div
        v-for="[convId, askEntry] in chat.backgroundAskRequests"
        :key="askEntry.payload.request_id"
        class="auth-notice"
        role="alert"
      >
        <div class="notice-head">
          <ListChecks :size="14" class="notice-icon" aria-hidden="true" />
          <span class="notice-conv" :title="convTitle(convId)">{{ convTitle(convId) }}</span>
        </div>
        <button class="notice-body" type="button" @click="jumpTo(convId)">
          <div class="notice-tool">{{ askEntry.payload.question }}</div>
          <div class="notice-hint">
            {{ askEntry.payload.multiple ? "多选" : "单选" }} · {{ askEntry.payload.options.length }} 个选项 · 点击去作答
          </div>
        </button>
        <div class="notice-actions">
          <button
            class="notice-btn notice-btn-deny"
            type="button"
            @click="dismissAsk(askEntry.payload.request_id)"
          >跳过</button>
          <button class="notice-btn notice-btn-allow" type="button" @click="jumpTo(convId)">去作答</button>
        </div>
      </div>
    </TransitionGroup>
  </div>
</template>

<style scoped>
.auth-notice-stack {
  position: fixed;
  right: 16px;
  bottom: 16px;
  z-index: var(--ip-z-notification);
  display: flex;
  flex-direction: column;
  gap: var(--ip-spacing-2_5);
  width: 300px;
  max-width: calc(100vw - 32px);
  pointer-events: none; /* 容器不挡下层交互，条目自身恢复 */
}
.auth-notice {
  pointer-events: auto;
  background: var(--ip-color-bg-elevated);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-lg);
  box-shadow: var(--ip-shadow-lg);
  overflow: hidden;
}

.notice-head {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-1_5);
  padding: var(--ip-spacing-2) var(--ip-spacing-3) var(--ip-spacing-1_5);
}
.notice-icon { color: var(--ip-primary-600); flex-shrink: 0; }
.notice-conv {
  flex: 1;
  font-size: var(--ip-text-caption-size);
  font-weight: var(--ip-font-weight-medium);
  color: var(--ip-color-text-primary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.notice-countdown {
  font-size: var(--ip-text-caption-size);
  font-family: var(--ip-font-mono, monospace);
  color: var(--ip-color-text-tertiary);
  font-variant-numeric: tabular-nums;
  flex-shrink: 0;
}
.notice-countdown.urgent { color: var(--ip-danger-base); }

.notice-body {
  display: block;
  width: 100%;
  text-align: left;
  border: none;
  background: none;
  cursor: pointer;
  padding: 0 var(--ip-spacing-3) var(--ip-spacing-2);
  font: inherit;
  color: inherit;
}
.notice-body:hover .notice-hint { color: var(--ip-primary-600); }
.notice-tool {
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-primary);
  font-weight: var(--ip-font-weight-medium);
}
.notice-path {
  font-size: var(--ip-text-caption-size);
  font-family: var(--ip-font-mono, monospace);
  color: var(--ip-color-text-secondary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  margin-top: 2px;
}
.notice-paths {
  display: flex;
  flex-direction: column;
  gap: var(--ip-spacing-1_5);
  margin-top: var(--ip-spacing-1_5);
}
.notice-path-row {
  display: grid;
  grid-template-columns: auto minmax(0, 1fr) auto;
  align-items: baseline;
  gap: var(--ip-spacing-1_5);
  font-size: var(--ip-text-caption-size);
}
.notice-path-label { color: var(--ip-color-text-tertiary); }
.notice-path-detail {
  display: flex;
  flex-direction: column;
  gap: var(--ip-spacing-1);
  min-width: 0;
}
.notice-resolved-path {
  display: flex;
  flex-wrap: wrap;
  gap: var(--ip-spacing-1);
}
.notice-path-value {
  font-family: var(--ip-font-mono);
  color: var(--ip-color-text-secondary);
  overflow-wrap: anywhere;
}
.notice-path-status { color: var(--ip-success-text); white-space: nowrap; }
.notice-path-status.pending { color: var(--ip-warning-text); }
.notice-hint {
  font-size: var(--ip-text-caption-size);
  color: var(--ip-color-text-tertiary);
  margin-top: 4px;
  transition: color var(--ip-duration-fast) var(--ip-ease-out);
}

.notice-actions {
  display: flex;
  gap: var(--ip-spacing-1_5);
  padding: 0 var(--ip-spacing-3) var(--ip-spacing-2_5);
}
.notice-btn {
  flex: 1;
  padding: 5px var(--ip-spacing-2_5);
  border-radius: var(--ip-radius-md);
  font-size: var(--ip-text-caption-size);
  font-weight: var(--ip-font-weight-medium);
  cursor: pointer;
  border: none;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.notice-btn-deny { background: var(--ip-color-bg-tertiary); color: var(--ip-color-text-secondary); }
.notice-btn-deny:hover { background: var(--ip-danger-bg); color: var(--ip-danger-base); }
.notice-btn-allow { background: var(--ip-primary-500); color: white; }
.notice-btn-allow:hover { opacity: 0.9; }

.auth-notice-enter-active { transition: opacity 0.22s var(--ip-ease-out), transform 0.22s var(--ip-ease-out); }
.auth-notice-leave-active { transition: opacity 0.16s ease-in, transform 0.16s ease-in; position: absolute; width: 100%; }
.auth-notice-enter-from { opacity: 0; transform: translateX(24px); }
.auth-notice-leave-to { opacity: 0; transform: translateX(24px); }
.auth-notice-move { transition: transform 0.22s var(--ip-ease-out); }
</style>
