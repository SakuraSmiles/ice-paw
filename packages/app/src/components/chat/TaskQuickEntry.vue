<script setup lang="ts">
// TaskQuickEntry.vue — 侧栏定时任务快速入口（设置按钮上方）。
// 形态（2026-09-20 用户定稿）：默认两行——上行 = 最近一次执行（状态点 + 名 +
// 相对时），下行 = 最近一次将要执行（Clock + 名 + timeUntil 预告）；两行任一
// 存在才渲染（无任务整体隐藏）。hover 展开最近 3 条执行记录 + 管理入口。
// 数据 = 30s 轮询（tasks 列表取 next_run 最近的启用任务 + recentRuns 最近
// 执行）；OS 失焦通知同一轮询驱动（新终态 run 且 document.hidden → 系统通知，
// 恰一次语义）。
import { computed, onMounted, onUnmounted, ref, nextTick, useId } from "vue";
import { useRouter } from "vue-router";
import {
  isPermissionGranted,
  requestPermission,
  sendNotification,
} from "@tauri-apps/plugin-notification";
import { bridge } from "../../api/bridge";
import { useEscapeStack } from "../../composables/useEscapeStack";
import { useClickOutside } from "../../composables/useClickOutside";
import { timeAgo, timeUntil } from "../../utils/time";
import { scheduledTaskNotification, scheduledTaskReason, scheduledTaskStatus } from "../../utils/scheduledTaskStatus";
import type { RecentTaskRun, ScheduledTaskView } from "../../types";

const router = useRouter();
const recent = ref<RecentTaskRun[]>([]);
const nextTask = ref<ScheduledTaskView | null>(null);
const wrapRef = ref<HTMLElement | null>(null);
const panelRef = ref<HTMLElement | null>(null);
const panelOpen = ref(false);
const panelId = useId();
let entryTrigger: HTMLButtonElement | null = null;
let returningFocus = false;
function closePanel(returnFocus = false) {
  panelOpen.value = false;
  if (returnFocus) {
    returningFocus = true;
    (entryTrigger ?? wrapRef.value?.querySelector<HTMLButtonElement>(".entry-line"))?.focus();
    returningFocus = false;
  }
}
function onFocusin(event: FocusEvent) {
  const target = event.target as HTMLElement;
  if (target.matches(".entry-line")) entryTrigger = target as HTMLButtonElement;
  if (!returningFocus) panelOpen.value = recent.value.length > 0;
}
function onFocusout(event: FocusEvent) {
  if (event.relatedTarget) {
    if (!wrapRef.value?.contains(event.relatedTarget as Node)) closePanel();
    return;
  }
  void nextTick(() => { if (!wrapRef.value?.contains(document.activeElement)) closePanel(); });
}
function onMouseleave(event: MouseEvent) {
  if (event.relatedTarget && wrapRef.value?.contains(event.relatedTarget as Node)) return;
  if (!wrapRef.value?.contains(document.activeElement)) closePanel();
}
async function onEntryKeydown(event: KeyboardEvent) {
  if (!recent.value.length || !["ArrowDown", "ArrowUp"].includes(event.key)) return;
  event.preventDefault();
  entryTrigger = event.currentTarget as HTMLButtonElement;
  panelOpen.value = true;
  await nextTick();
  if (!panelOpen.value) return;
  const buttons = panelRef.value?.querySelectorAll<HTMLButtonElement>("button");
  buttons?.[event.key === "ArrowUp" ? buttons.length - 1 : 0]?.focus();
}
function onPanelKeydown(event: KeyboardEvent) {
  if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
  const buttons = [...(panelRef.value?.querySelectorAll<HTMLButtonElement>("button") ?? [])];
  if (!buttons.length) return;
  event.preventDefault();
  const index = buttons.indexOf(document.activeElement as HTMLButtonElement);
  const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1
    : (index + (event.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
  buttons[next].focus();
}
function openSettings() {
  closePanel();
  void router.push("/settings/tasks");
}
useEscapeStack(() => closePanel(true), () => panelOpen.value && recent.value.length > 0);
useClickOutside(wrapRef, () => closePanel(), () => panelOpen.value, { capture: true });
let timer: ReturnType<typeof setInterval> | null = null;

/** 最近一次将要执行：启用 ∧ 有 next_run 的任务中 next_run 最小者 */
function pickNextTask(list: ScheduledTaskView[]): ScheduledTaskView | null {
  let best: ScheduledTaskView | null = null;
  for (const t of list) {
    if (!t.enabled || !t.next_run) continue;
    if (!best || t.next_run < best.next_run!) best = t;
  }
  return best;
}

// ===== OS 失焦通知：按任务终态区分完成/未完成/停止/错过 =====
// 恰一次语义：run_id 进已通知集不再重发（容量 50 滚动防泄漏）；聚焦时静默
// （用户自己能看到入口）。权限失败静默降级（入口可见性兜底）。
let notifiedRunIds = new Set<string>();
let notifReady = false;

async function ensureNotifPermission(): Promise<void> {
  if (notifReady) return;
  try {
    if (!(await isPermissionGranted())) {
      notifReady = (await requestPermission()) === "granted";
    } else {
      notifReady = true;
    }
  } catch { notifReady = false; }
}

function maybeNotify(list: RecentTaskRun[]): void {
  if (!notifReady || !document.hidden) return;
  for (const r of list) {
    const notification = scheduledTaskNotification(r);
    if (!notification || notifiedRunIds.has(r.run_id)) continue;
    notifiedRunIds.add(r.run_id);
    sendNotification(notification);
  }
  if (notifiedRunIds.size > 50) {
    notifiedRunIds = new Set([...notifiedRunIds].slice(-50));
  }
}

async function refresh() {
  try {
    const [list, runs] = await Promise.all([
      bridge.tasks.list(),
      bridge.tasks.recentRuns(3),
    ]);
    nextTask.value = pickNextTask(list);
    recent.value = runs;
    if (!runs.length) closePanel();
    maybeNotify(runs);
  } catch { /* 下轮再试——快速入口是非关键路径，不弹错误 */ }
}

onMounted(() => {
  ensureNotifPermission();
  refresh();
  timer = setInterval(refresh, 30_000);
});
onUnmounted(() => { if (timer) clearInterval(timer); });

const lastRun = computed(() => recent.value[0] ?? null);
/** 两行任一存在才渲染（无任务整体隐藏） */
const visible = computed(() => !!lastRun.value || !!nextTask.value);

</script>

<template>
  <div v-if="visible" ref="wrapRef" class="task-entry" @mouseenter="panelOpen = recent.length > 0" @mouseleave="onMouseleave" @focusin="onFocusin" @focusout="onFocusout">
    <!-- 上行：最近一次执行（状态胶囊 + 名 + 相对时） -->
    <button v-if="lastRun" class="entry-line" :title="scheduledTaskReason(lastRun) || '定时任务'" :aria-expanded="panelOpen" :aria-controls="panelId" @click="openSettings" @keydown="onEntryKeydown">
      <span :class="['tag', `tag--${scheduledTaskStatus(lastRun.status).tone}`]">{{ scheduledTaskStatus(lastRun.status).label }}</span>
      <span class="entry-name">{{ lastRun.task_name }}</span>
      <span class="entry-time">{{ timeAgo(lastRun.started_at) }}</span>
    </button>
    <!-- 下行：最近一次将要执行（「下一次」胶囊 + 名 + 预告）——胶囊等宽两行对齐 -->
    <button v-if="nextTask" class="entry-line" title="定时任务" :aria-expanded="recent.length ? panelOpen : undefined" :aria-controls="recent.length ? panelId : undefined" @click="openSettings" @keydown="onEntryKeydown">
      <span class="tag tag--next">下一次</span>
      <span class="entry-name">{{ nextTask.name }}</span>
      <span class="entry-time">{{ timeUntil(nextTask.next_run!) }}</span>
    </button>
    <!-- hover 展开面板（最近 3 条执行） -->
    <div v-if="recent.length" :id="panelId" ref="panelRef" class="entry-pop" :class="{ open: panelOpen }" :aria-hidden="!panelOpen" :inert="!panelOpen" role="region" aria-label="最近任务记录" @keydown="onPanelKeydown">
      <button
        v-for="r in recent" :key="r.run_id"
        class="pop-row" :title="scheduledTaskReason(r) || r.summary || undefined" @click="openSettings"
      >
        <span :class="['tag', `tag--${scheduledTaskStatus(r.status).tone}`]">{{ scheduledTaskStatus(r.status).label }}</span>
        <span class="pop-name">{{ r.task_name }}</span>
        <span class="pop-time">{{ timeAgo(r.started_at) }}</span>
        <span v-if="scheduledTaskReason(r)" class="pop-reason">{{ scheduledTaskReason(r) }}</span>
      </button>
      <button class="pop-manage" @click="openSettings">管理定时任务…</button>
    </div>
  </div>
</template>

<style scoped>
.task-entry { position: relative; margin: 0 var(--ip-spacing-3) var(--ip-spacing-1); flex-shrink: 0; display: flex; flex-direction: column; gap: 1px; }

/* 入口行：grid 三列硬对齐（用户拍板 2026-09-20）——状态列固定宽 / 中间名字
   从左往右 / 右列时间右对齐；列位锁定不受内容宽度影响（flex 的 min-width
   在中文字符宽度差异下仍有像素级漂移，grid 模板列彻底消除） */
.entry-line { display: grid; grid-template-columns: 3.5em minmax(0, 1fr) auto; align-items: center; column-gap: 6px; width: 100%; padding: var(--ip-spacing-1) var(--ip-spacing-2_5); border: none; border-radius: var(--ip-radius-md); background: transparent; color: var(--ip-color-text-secondary); font: inherit; font-size: var(--ip-text-micro-size); cursor: pointer; transition: background-color var(--ip-duration-fast) var(--ip-ease-out), color var(--ip-duration-fast) var(--ip-ease-out); }
.entry-line:hover { background-color: var(--ip-color-bg-tertiary); color: var(--ip-color-text-primary); }
.entry-pop.open { opacity: 1; visibility: visible; transform: translateY(0); }

/* 状态胶囊：grid 首列整列填充居中（列宽已由模板锁定 3.5em） */
.tag {
  width: 100%;
  text-align: center;
  line-height: 1.4;
  font-size: var(--ip-text-micro-size);
  color: var(--ip-color-text-disabled);
  white-space: nowrap;
}
.tag--success { color: var(--ip-success-text); }
.tag--danger { color: var(--ip-danger-text); }
.tag--warning { color: var(--ip-warning-text); }
.tag--neutral { color: var(--ip-color-text-disabled); }
.tag--next { color: var(--ip-primary-600); }
.entry-name { justify-self: start; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: var(--ip-color-text-primary); }
.entry-time { justify-self: end; color: var(--ip-color-text-disabled); }

/* hover 面板：绝对定位于入口上方（footer 区在底部），与收起态 flyout 同 z 档 */
.entry-pop { position: absolute; bottom: calc(100% + 4px); left: 0; right: 0; z-index: var(--ip-z-dropdown, 100); display: flex; flex-direction: column; padding: var(--ip-spacing-1_5); border: 1px solid var(--ip-color-border-default); border-radius: var(--ip-radius-md); background: var(--ip-color-bg-secondary); box-shadow: 0 6px 20px rgba(0, 0, 0, 0.14); opacity: 0; visibility: hidden; transform: translateY(4px); transition: opacity var(--ip-duration-fast) var(--ip-ease-out), transform var(--ip-duration-fast) var(--ip-ease-out), visibility var(--ip-duration-fast); }
/* 透明命中桥覆盖视觉间隔并略越过边框，鼠标进入记录面板前不因穿过空隙而关闭。 */
.entry-pop::before { content: ""; position: absolute; top: 100%; left: 0; right: 0; height: calc(var(--ip-spacing-1) + 2px); }

.pop-row { display: grid; grid-template-columns: 3.5em minmax(0, 1fr) auto; align-items: center; column-gap: 6px; width: 100%; padding: var(--ip-spacing-1_5) var(--ip-spacing-2); border: none; border-radius: var(--ip-radius-sm); background: transparent; color: var(--ip-color-text-secondary); font: inherit; font-size: var(--ip-text-micro-size); cursor: pointer; text-align: left; }
.pop-row:hover { background: var(--ip-color-bg-tertiary); }
.pop-name { justify-self: start; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: var(--ip-color-text-primary); }
.pop-time { justify-self: end; color: var(--ip-color-text-disabled); }
.pop-reason { grid-column: 2 / -1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; color: var(--ip-color-text-secondary); }
.pop-manage { margin-top: 2px; padding: var(--ip-spacing-1_5) var(--ip-spacing-2); border: none; border-top: 1px solid var(--ip-color-border-default); background: transparent; color: var(--ip-primary-600); font: inherit; font-size: var(--ip-text-micro-size); cursor: pointer; text-align: left; }
.pop-manage:hover { color: var(--ip-primary-700, var(--ip-primary-600)); }
</style>
