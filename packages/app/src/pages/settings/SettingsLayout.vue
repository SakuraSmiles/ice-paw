<script setup lang="ts">
// SettingsLayout.vue — 设置布局
// 顶部：统一风格头部 | 下方：左侧独立菜单卡片 + 右侧内容融入背景
import { computed, nextTick, onActivated, onBeforeUnmount, onDeactivated, onMounted, reactive, ref, watch } from "vue";
import { useRouter, useRoute } from "vue-router";
import { Clock } from "@lucide/vue";
import ErrorBanner from "../../components/common/ErrorBanner.vue";
import { reportNavigation } from "../../utils/navigationDiagnostics";

const router = useRouter();
const route = useRoute();

const categories = [
  { key: "general", label: "通用", en: "GENERAL", icon: "settings" },
  { key: "models", label: "模型", en: "MODELS", icon: "models" },
  { key: "agents", label: "智能体", en: "AGENTS", icon: "agent" },
  { key: "mcp", label: "工具集", en: "TOOLS", icon: "mcp" },
  { key: "kb", label: "知识库", en: "KNOWLEDGE", icon: "kb" },
  { key: "tasks", label: "定时任务", en: "TASKS", icon: "tasks" },
  { key: "logs", label: "日志", en: "LOGS", icon: "logs" },
  { key: "about", label: "关于", en: "ABOUT", icon: "about" },
];

const activeCategory = computed(() => {
  const seg = route.path.split("/").pop() || "general";
  return seg;
});

// 路由决定选中项，动画只跟随几何变化；任何动画/模块加载都不锁菜单。
const navEl = ref<HTMLElement | null>(null);
const indicator = reactive({ top: 0, height: 0, width: "0px" });
const indicatorStyle = computed(() => ({
  top: `${indicator.top}px`, height: `${indicator.height}px`, width: indicator.width,
}));
const navigationError = ref(false);
let failedKey: string | undefined;
let active = true;
let navigation = 0;
let resizeObserver: ResizeObserver | undefined;

function placeBar() {
  if (!active) return;
  const nav = navEl.value;
  const button = nav?.querySelector<HTMLElement>(`[data-nav-key="${activeCategory.value}"]`);
  if (!nav || !button) return;
  const navRect = nav.getBoundingClientRect();
  const rect = button.getBoundingClientRect();
  indicator.top = rect.top - navRect.top;
  indicator.height = rect.height;
  indicator.width = `${rect.width}px`;
}

async function navigate(key: string) {
  if (!active) return;
  // 即使目标是当前路由也提交：它可能是在取消尚未完成的另一条导航。
  const current = ++navigation;
  const started = window.performance.now();
  navigationError.value = false;
  failedKey = undefined;
  try {
    await router.push(`/settings/${key}`);
    // Vue Router 自行处理竞争与取消；视觉选中项始终来自已提交路由。
  } catch {
    if (!active || current !== navigation) return;
    failedKey = key;
    navigationError.value = true;
    reportNavigation("settings", "route", "failed", window.performance.now() - started);
  }
}

function retryNavigation() {
  if (failedKey) void navigate(failedKey);
}

onMounted(() => {
  placeBar();
  if (typeof ResizeObserver !== "undefined") {
    resizeObserver = new ResizeObserver(placeBar);
    if (navEl.value) resizeObserver.observe(navEl.value);
  }
});
onActivated(() => {
  active = true;
  void nextTick(placeBar);
});
onDeactivated(() => {
  active = false;
  ++navigation;
  navigationError.value = false;
  failedKey = undefined;
});
watch(activeCategory, () => {
  navigationError.value = false;
  failedKey = undefined;
  void nextTick(placeBar);
}, { flush: "post" });
onBeforeUnmount(() => {
  active = false;
  ++navigation;
  resizeObserver?.disconnect();
});
</script>

<template>
  <div class="settings-page">
    <!-- 顶部：与聊天头部风格统一 -->
    <header class="settings-header">
      <div class="settings-heading">
        <h1 class="header-title">设置</h1>
        <span class="header-sub">SYSTEM / SETTINGS</span>
      </div>
    </header>

    <!-- 下方：留白区域 -->
    <div class="settings-body">
      <!-- 左菜单（独立卡片） -->
      <nav ref="navEl" class="settings-nav" aria-label="设置分类">
        <!-- 指示条以 CSS 过渡跟随选中项，不参与导航时序。 -->
        <span class="nav-indicator" :style="indicatorStyle" aria-hidden="true"></span>
        <button
          v-for="cat in categories"
          :key="cat.key"
          :data-nav-key="cat.key"
          :class="['nav-item', { active: activeCategory === cat.key }]"
          :aria-current="activeCategory === cat.key ? 'page' : undefined"
          type="button"
          @click="navigate(cat.key)"
        >
          <span class="nav-icon">
            <!-- 设置图标 -->
            <svg v-if="cat.icon === 'settings'" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="3" />
              <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83-2.83l.06-.06A1.65 1.65 0 0 0 4.68 15a1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 2.83-2.83l.06.06A1.65 1.65 0 0 0 9 4.68a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 2.83l-.06.06A1.65 1.65 0 0 0 19.4 9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
            </svg>
            <!-- 模型图标（layers） -->
            <svg v-else-if="cat.icon === 'models'" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="12 2 2 7 12 12 22 7 12 2" /><polyline points="2 17 12 22 22 17" /><polyline points="2 12 12 17 22 12" />
            </svg>
            <!-- 智能体图标 -->
            <svg v-else-if="cat.icon === 'agent'" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <rect x="3" y="11" width="18" height="11" rx="2" ry="2" />
              <path d="M7 11V7a5 5 0 0 1 10 0v4" />
            </svg>
            <!-- 工具集图标 -->
            <svg v-else-if="cat.icon === 'mcp'" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M9 2v6" /><path d="M15 2v6" /><path d="M6 8h12v3a6 6 0 0 1-12 0V8z" /><path d="M12 17v5" />
            </svg>
            <!-- 知识库图标 -->
            <svg v-else-if="cat.icon === 'kb'" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M4 19.5A2.5 2.5 0 0 1 6.5 17H20" /><path d="M6.5 2H20v20H6.5A2.5 2.5 0 0 1 4 19.5v-15A2.5 2.5 0 0 1 6.5 2z" />
            </svg>
            <!-- 定时任务图标（Lucide——新代码图标一律 Lucide，存量手写渐进替换） -->
            <Clock v-else-if="cat.icon === 'tasks'" :size="16" />
            <!-- 日志图标 -->
            <svg v-else-if="cat.icon === 'logs'" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" /><polyline points="14 2 14 8 20 8" /><line x1="8" y1="13" x2="16" y2="13" /><line x1="8" y1="17" x2="13" y2="17" />
            </svg>
            <!-- 关于图标（info 圆） -->
            <svg v-else-if="cat.icon === 'about'" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <circle cx="12" cy="12" r="10" /><path d="M12 16v-4" /><path d="M12 8h.01" />
            </svg>
          </span>
          <span class="nav-text">
            <span class="nav-label">{{ cat.label }}</span>
            <span class="nav-en">{{ cat.en }}</span>
          </span>
        </button>
      </nav>

      <!-- 右内容（融入背景） -->
      <div class="settings-content">
        <ErrorBanner v-if="navigationError" title="页面未能切换" detail="导航未完成，可以重试或选择其他设置。" @retry="retryNavigation" />
        <router-view v-slot="{ Component, route: childRoute }">
          <keep-alive>
            <component :is="Component" :key="String(childRoute.name)" />
          </keep-alive>
        </router-view>
      </div>
    </div>
  </div>
</template>

<style scoped>
.settings-page {
  height: 100%;
  display: flex;
  flex-direction: column;
  background-color: var(--ip-color-bg-primary);
}

/* ===== 统一风格头部 ===== */
.settings-header {
  display: flex;
  align-items: center;
  padding: 14px var(--ip-spacing-8);
  /* 74px = 68(原行高) + 6(高低差补偿)——让本头分割线对齐侧栏分割线（窗口顶
     110px = 36 TitleBar + 74 header），DSH 副标题放下方后保持行高不塌 */
  min-height: 74px;
  border-bottom: 1px solid var(--ip-color-border-default);
  background-color: var(--ip-color-bg-chat-header); /* blur 2026-10-28 随令牌实色化退役 */
  flex-shrink: 0;
}

/* 主标题 + 副标题上下两行（对齐 ChatHeader 的 header-info 两行结构）：
   主标题保持 18px h3；副标题 = DSH 等宽档案小字，放下方非右侧 */
.settings-heading {
  display: flex;
  flex-direction: column;
  gap: 3px;
}

.header-title {
  font-size: var(--ip-text-h3-size);
  font-weight: var(--ip-font-weight-semibold);
  color: var(--ip-color-text-primary);
  margin: 0;
}

.header-sub {
  font-family: var(--ip-font-mono);
  font-size: var(--ip-text-micro-size);
  letter-spacing: 0.24em;
  color: var(--ip-color-text-tertiary);
}

/* ===== 留白区域 ===== */
.settings-body {
  flex: 1;
  padding: var(--ip-spacing-6) var(--ip-spacing-8);
  min-height: 0;
  display: flex;
  align-items: flex-start;
  gap: var(--ip-spacing-3);
}

/* ===== 左菜单（纯文本导航） ===== */
.settings-nav {
  width: auto;
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 2px;
  padding: 78px var(--ip-spacing-8) 0 0;
  background: none;
  border: none;
  border-radius: 0;
  flex-shrink: 0;
  position: relative; /* 承载绝对定位的滑动指示条（阴刻底） */
}

/* 动画只跟随当前路由；连续点击可直接改变过渡目标。 */
.nav-indicator {
  position: absolute;
  left: 0;
  z-index: var(--ip-z-base);
  background: var(--ip-primary-500);
  border-radius: var(--ip-radius-lg);
  pointer-events: none;
  transition:
    top var(--ip-duration-modal) var(--ip-ease-in-out),
    height var(--ip-duration-modal) var(--ip-ease-in-out),
    width var(--ip-duration-message) var(--ip-ease-spring);
}

.nav-item {
  position: relative;
  z-index: var(--ip-z-raised); /* 文本压在指示条之上，背景透明让阴刻底透出 */
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-2_5);
  width: 100%;
  padding: var(--ip-spacing-2_5) var(--ip-spacing-3) var(--ip-spacing-2_5) var(--ip-spacing-4);
  text-align: left;
  cursor: pointer;
  border: none;
  background: transparent;
  font: inherit;
  color: inherit;
}

.nav-item:hover .nav-label {
  color: var(--ip-color-text-primary);
}

/* 阴刻选中态：文字/图标反色为全局背景底色（阴刻底由 .nav-indicator 提供） */
.nav-item.active .nav-label {
  color: var(--ip-color-bg-primary);
  font-weight: var(--ip-font-weight-medium);
}

.nav-item.active .nav-en {
  color: var(--ip-color-bg-primary);
}

.nav-icon {
  width: 18px;
  height: 18px;
  flex-shrink: 0;
  color: var(--ip-color-icon-muted);
  transition: color var(--ip-duration-message) var(--ip-ease-out);
}

.nav-item.active .nav-icon {
  color: var(--ip-color-bg-primary);
}

.nav-label {
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-secondary);
  transition: color var(--ip-duration-message) var(--ip-ease-out);
}

/* 中英双行标签：中文主名 + 英文等宽副标（DSH 档案标签） */
.nav-text {
  display: flex;
  flex-direction: column;
  gap: 1px;
}

.nav-en {
  font-family: var(--ip-font-mono);
  font-size: var(--ip-text-micro-size);
  letter-spacing: 0.16em;
  color: var(--ip-color-text-disabled);
  transition: color var(--ip-duration-message) var(--ip-ease-out);
}

/* ===== 右内容 ===== */
.settings-content {
  flex: 1;
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  align-self: stretch;
  /* 内容列统一限宽居中（GitHub/Linear settings 先例，与项目设置 tab 的 960px
     同值）：五个二级页同宽，消除「通用 780px 收窄 vs 其余全宽」切页时的宽度
     跳变割裂感；flex 剩余空间由 auto margin 吸收实现居中 */
  width: 100%;
  max-width: 960px;
  margin: 0 auto;
}
</style>
