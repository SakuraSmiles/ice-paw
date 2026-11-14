<script setup lang="ts">
// LogSettings.vue — 运行日志（设置→日志）
// 读取磁盘日志文件末尾若干行，按级别高亮展示；支持手动刷新 / 自动刷新。
import { ref, computed, onMounted, onUnmounted, onActivated, onDeactivated, nextTick } from "vue";
import { bridge } from "../../api/bridge";
import { formatTime } from "../../utils/time";
import Switch from "../../components/common/Switch.vue";
import ErrorBanner from "../../components/common/ErrorBanner.vue";
import { msgOf, stripInvokePrefix } from "../../utils/errors";
import { usePerfProbeStore } from "../../stores/perfProbe";

const perf = usePerfProbeStore();

const AUTO_INTERVAL_MS = 5000;

const rawLines = ref<string[]>([]);
const loading = ref(false);
const loaded = ref(false);
const refreshing = computed(() => loading.value && loaded.value);
let loadRequest = 0;
const error = ref("");
const autoRefresh = ref(false);
let autoTimer: number | null = null;

// 滚动容器引用（自动刷到底部，最新日志在末尾）
const bodyRef = ref<HTMLElement | null>(null);

interface LogEntry {
  raw: string;
  time: string; // 本地 HH:MM:SS（解析失败为空）
  fullTime: string; // 原始时间戳（tooltip）
  level: string; // INFO/WARN/...（解析失败为空）
  target: string;
  message: string;
  parsed: boolean;
}

// tracing 默认 fmt：<RFC3339>  <LEVEL> <target>: <message>
const LOG_RE =
  /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?)\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s+(.+?):\s?(.*)$/;

/** RFC3339(UTC) → 配置时区下 HH:MM:SS；解析失败回退原始字符串 */
function toLocalTime(fullTime: string): string {
  // JS Date 仅毫秒精度，截断微秒位避免 Invalid Date
  const norm = fullTime.replace(/\.\d+/, (m) => m.slice(0, 4));
  const d = new Date(norm);
  if (Number.isNaN(d.getTime())) return fullTime;
  return formatTime(norm, true);
}

function parseLine(line: string): LogEntry {
  const m = LOG_RE.exec(line);
  if (!m) {
    return { raw: line, time: "", fullTime: "", level: "", target: "", message: line, parsed: false };
  }
  const [, fullTime, level, target, message] = m;
  return {
    raw: line,
    time: toLocalTime(fullTime),
    fullTime,
    level,
    target,
    message,
    parsed: true,
  };
}

const entries = computed<LogEntry[]>(() => rawLines.value.map(parseLine));
const count = computed(() => rawLines.value.length);

function levelClass(level: string): string {
  switch (level) {
    case "ERROR":
      return "lvl-error";
    case "WARN":
      return "lvl-warn";
    case "INFO":
      return "lvl-info";
    case "DEBUG":
      return "lvl-debug";
    case "TRACE":
      return "lvl-trace";
    default:
      return "lvl-raw";
  }
}

async function load() {
  if (loading.value) return;
  const request = ++loadRequest;
  loading.value = true;
  error.value = "";
  try {
    const lines = await bridge.logs.get();
    if (request !== loadRequest) return;
    rawLines.value = lines;
    loaded.value = true;
    await nextTick();
    if (request !== loadRequest) return;
    scrollToBottom();
  } catch (e) {
    if (request !== loadRequest) return;
    error.value = stripInvokePrefix(msgOf(e));
  } finally {
    if (request === loadRequest) loading.value = false;
  }
}

function scrollToBottom() {
  const el = bodyRef.value;
  if (el) el.scrollTop = el.scrollHeight;
}

/** Switch 切换自动刷新 */
function onAutoChange(on: boolean) {
  autoRefresh.value = on;
  if (autoTimer) {
    clearInterval(autoTimer);
    autoTimer = null;
  }
  if (on) {
    autoTimer = window.setInterval(load, AUTO_INTERVAL_MS);
  }
}

onMounted(load);
// keep-alive 生命周期（设置页挂在路由级 keep-alive 下，离开只触发 deactivated，
// onUnmounted 不会跑）：自动刷新定时器若不在停用时清掉，会挂满整个应用生命
// 周期——隐藏页每 5s 一次 invoke + 全量重渲，永不停止。停用即停、回页按
// 开关状态重启；onUnmounted 仅作非缓存卸载的兜底。
onDeactivated(() => {
  loadRequest++;
  loading.value = false;
  if (autoTimer) { clearInterval(autoTimer); autoTimer = null; }
});
let activatedOnce = false;
onActivated(() => {
  if (!activatedOnce) { activatedOnce = true; return; }
  void load();
  if (autoRefresh.value && !autoTimer) {
    autoTimer = window.setInterval(load, AUTO_INTERVAL_MS);
  }
});
onUnmounted(() => {
  loadRequest++;
  if (autoTimer) clearInterval(autoTimer);
});
</script>

<template>
  <div class="settings-content-inner">
    <div v-if="refreshing" class="refresh-progress" role="progressbar" aria-label="正在刷新日志" />
    <div class="content-header">
      <div class="content-heading">
        <h2 class="content-title">运行日志</h2>
        <span class="content-en">LOGS</span>
      </div>
      <div class="header-actions">
        <label class="auto-toggle" title="每 5 秒自动刷新">
          <span>自动刷新</span>
          <Switch :model-value="autoRefresh" @update:model-value="onAutoChange" />
        </label>
        <button type="button" class="refresh-btn" :disabled="loading" @click="load">
          <svg
            class="refresh-icon"
            :class="{ spinning: loading }"
            width="14" height="14" viewBox="0 0 24 24"
            fill="none" stroke="currentColor" stroke-width="2"
            stroke-linecap="round" stroke-linejoin="round"
          >
            <polyline points="23 4 23 10 17 10" />
            <polyline points="1 20 1 14 7 14" />
            <path d="M3.51 9a9 9 0 0 1 14.85-3.36L23 10M1 14l4.64 4.36A9 9 0 0 0 20.49 15" />
          </svg>
          <span>{{ loading ? "刷新中" : "刷新" }}</span>
        </button>
      </div>
    </div>

    <!-- 主线程长任务探针（2026-11-04 线程饥饿根治批）：≥100ms 任务环形 50 条。
         诊断「卡顿的主线程源」与修复前后对比——与上方后端日志时间戳对照定位。 -->
    <div v-if="perf.records.length" class="perf-card">
      <div class="perf-head">
        <span class="perf-title">主线程长任务（本次会话 ≥100ms）</span>
        <button type="button" class="refresh-btn" @click="perf.clear()">清空</button>
      </div>
      <div class="perf-body">
        <div v-for="r in perf.records" :key="r.id" class="perf-line">
          <span class="log-time">{{ r.at.slice(11, 23) }}</span>
          <span class="perf-dur">{{ r.durationMs }} ms</span>
          <span class="perf-name">{{ r.name || "（无归因）" }}</span>
        </div>
      </div>
      <div class="perf-foot">最近 {{ perf.records.length }} 条（常驻观察，观察者近零成本；时间为本地时刻）</div>
    </div>

    <div class="log-area">
      <div class="log-card">
        <!-- 加载中 -->
        <div v-if="loading && !loaded" class="log-state">加载中…</div>
        <!-- 错误 -->
        <ErrorBanner
          v-if="error"
          variant="banner"
          title="读取日志失败"
          :detail="error"
          retry-label="重试"
          @retry="load"
        />
        <!-- 空 -->
        <div v-if="!rawLines.length && !loading && !error" class="log-state">暂无日志记录</div>
        <!-- 日志列表 -->
        <div v-if="rawLines.length" ref="bodyRef" class="log-body">
          <div
            v-for="(entry, i) in entries"
            :key="i"
            class="log-line"
            :class="[levelClass(entry.level), { 'log-continuation': !entry.parsed }]"
          >
            <span class="log-time" :title="entry.fullTime">{{ entry.time || "—" }}</span>
            <span class="log-level">{{ entry.level || "·" }}</span>
            <span class="log-target">{{ entry.target }}</span>
            <span class="log-msg">{{ entry.message }}</span>
          </div>
        </div>
      </div>

      <!-- 行数（极简：无框无底色，仅右下角淡字） -->
      <div v-if="rawLines.length" class="log-foot">{{ count }} 行</div>
    </div>
  </div>
</template>

<style scoped>
.settings-content-inner {
  position: relative;
  flex: 1;
  display: flex;
  flex-direction: column;
  padding: 0;
  min-height: 0;
}

.refresh-progress { position: absolute; inset: 0 0 auto; height: 2px; overflow: hidden; pointer-events: none; background: var(--ip-primary-100); }
.refresh-progress::after { content: ""; display: block; width: 30%; height: 100%; background: var(--ip-primary-500); animation: settings-refresh 1.2s linear infinite; }
@keyframes settings-refresh { from { transform: translateX(-100%); } to { transform: translateX(400%); } }
@media (prefers-reduced-motion: reduce) { .refresh-progress::after { width: 100%; animation: none; } }

/* ===== 头部（与 McpSettings / KbSettings 一致） ===== */
.content-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--ip-spacing-5) var(--ip-spacing-7) 0;
  flex-shrink: 0;
  height: 72px;
  gap: var(--ip-spacing-3);
  border-bottom: 1px solid var(--ip-color-border-default);
}
.content-title {
  position: relative;
  font-size: var(--ip-text-h3-size);
  font-weight: var(--ip-font-weight-semibold);
  color: var(--ip-color-text-primary);
  margin: 0;
}

/* 标题下方分割线左端异色粗线段：宽=标题文字宽（自适应字数） */
.content-title::after {
  content: "";
  position: absolute;
  left: 0;
  bottom: -13px;
  width: 100%;
  height: 3px;
  background: var(--ip-accent-dsh);
}
.content-heading {
  display: flex;
  align-items: baseline;
  gap: var(--ip-spacing-3);
}
.content-en {
  font-family: var(--ip-font-mono);
  font-size: var(--ip-text-micro-size);
  letter-spacing: 0.2em;
  color: var(--ip-accent-dsh);
}

.header-actions {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-3);
}

/* 自动刷新开关 */
.auto-toggle {
  display: inline-flex;
  align-items: center;
  gap: var(--ip-spacing-2);
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-secondary);
  cursor: pointer;
  user-select: none;
}

/* 刷新按钮（与 app 文字按钮风格统一） */
.refresh-btn {
  display: inline-flex;
  align-items: center;
  gap: 5px;
  height: 28px;
  padding: 0 var(--ip-spacing-3);
  font-size: var(--ip-text-caption-size);
  font-weight: var(--ip-font-weight-medium);
  color: var(--ip-color-text-secondary);
  background: none;
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-md);
  cursor: pointer;
  white-space: nowrap;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.refresh-btn:hover:not(:disabled) {
  color: var(--ip-primary-600);
  border-color: var(--ip-primary-300);
  background-color: var(--ip-color-bg-tertiary);
}
.refresh-btn:disabled {
  opacity: 0.5;
  cursor: not-allowed;
}
.refresh-icon.spinning {
  animation: log-spin 0.9s linear infinite;
}
@keyframes log-spin {
  to { transform: rotate(360deg); }
}

/* ===== 主线程长任务探针区（2026-11-04：≥100ms 任务环形 50 条） ===== */
.perf-card {
  margin: var(--ip-spacing-4) var(--ip-spacing-7) 0;
  border: 1px solid var(--ip-color-border);
  border-radius: var(--ip-radius-md, 8px);
  background-color: var(--ip-color-bg-secondary);
  padding: var(--ip-spacing-3) var(--ip-spacing-4);
  font-family: var(--ip-font-mono);
  font-size: var(--ip-text-caption-size);
}
.perf-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: var(--ip-spacing-2);
  color: var(--ip-color-text-secondary);
}
.perf-title { font-weight: 600; }
.perf-body { max-height: 180px; overflow-y: auto; line-height: 1.75; }
.perf-line {
  display: flex;
  align-items: baseline;
  gap: var(--ip-spacing-3);
  color: var(--ip-color-text-secondary);
}
.perf-dur {
  flex-shrink: 0;
  min-width: 64px;
  font-variant-numeric: tabular-nums;
  color: var(--ip-warning-text);
}
.perf-name { color: var(--ip-color-text-tertiary); word-break: break-all; }
.perf-foot { margin-top: var(--ip-spacing-2); color: var(--ip-color-text-tertiary); }

/* ===== 日志区域（卡片容器，与 MCP 卡片同语言） ===== */
.log-area {
  flex: 1;
  min-height: 0;
  padding: var(--ip-spacing-5) var(--ip-spacing-7) var(--ip-spacing-6);
  display: flex;
  flex-direction: column;
}

.log-card {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  background-color: var(--ip-color-bg-secondary);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-lg);
  overflow: hidden;
}

/* ===== 日志正文 ===== */
.log-body {
  flex: 1;
  overflow-y: auto;
  padding: var(--ip-spacing-2) 0;
  font-family: var(--ip-font-mono);
  font-size: var(--ip-text-caption-size);
  line-height: 1.75;
}

.log-line {
  display: flex;
  align-items: flex-start;
  gap: var(--ip-spacing-3);
  padding: 0 var(--ip-spacing-4) 0 14px;
  /* 左侧 2px 严重度色条（默认透明，ERROR/WARN 着色） */
  border-left: 2px solid transparent;
  color: var(--ip-color-text-secondary);
  white-space: pre-wrap;
  word-break: break-word;
  transition: background-color var(--ip-duration-fast) var(--ip-ease-out);
}
.log-line:hover {
  background-color: var(--ip-color-bg-tertiary);
}

.log-time {
  flex-shrink: 0;
  color: var(--ip-color-text-tertiary);
  font-variant-numeric: tabular-nums;
}

.log-level {
  flex-shrink: 0;
  width: 44px;
  text-align: center;
  font-weight: var(--ip-font-weight-semibold);
  letter-spacing: 0.02em;
  color: var(--ip-color-text-tertiary);
}

.log-target {
  flex-shrink: 0;
  max-width: 160px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--ip-color-text-tertiary);
}

.log-msg {
  flex: 1;
  min-width: 0;
  color: var(--ip-color-text-primary);
}

/* 级别配色（全部走主题自适应的语义令牌） */
.lvl-error {
  border-left-color: var(--ip-danger-base);
}
.lvl-error .log-level {
  color: var(--ip-danger-base);
}
.lvl-error .log-msg {
  color: var(--ip-danger-text);
}

.lvl-warn {
  border-left-color: var(--ip-warning-base);
}
.lvl-warn .log-level {
  color: var(--ip-warning-base);
}
.lvl-warn .log-msg {
  color: var(--ip-warning-text);
}

.lvl-info .log-level {
  color: var(--ip-primary-500);
}

.lvl-debug .log-msg,
.lvl-trace .log-msg {
  color: var(--ip-color-text-tertiary);
}

/* 结构化解析失败的续行（堆栈/多行）缩进对齐 */
.log-continuation {
  padding-left: 72px;
  border-left-color: transparent;
}
.log-continuation .log-msg {
  color: var(--ip-color-text-tertiary);
  font-style: italic;
}

/* 行数提示（极简：卡片外、无框无底色，右下角淡字） */
.log-foot {
  flex-shrink: 0;
  margin-top: var(--ip-spacing-2);
  text-align: right;
  font-size: var(--ip-text-caption-size);
  color: var(--ip-color-text-tertiary);
}

/* ===== 状态占位 ===== */
.log-state {
  flex: 1;
  display: flex;
  align-items: center;
  justify-content: center;
  gap: var(--ip-spacing-2_5);
  color: var(--ip-color-text-tertiary);
  font-size: var(--ip-text-body-sm-size);
}
</style>
