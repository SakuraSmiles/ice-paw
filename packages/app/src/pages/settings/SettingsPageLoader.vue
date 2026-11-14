<script setup lang="ts">
// 模块加载属于内容区，不参与路由提交。每页包装实例由 SettingsLayout 的 KeepAlive 保留。
import { onActivated, onBeforeUnmount, onDeactivated, onMounted, ref, shallowRef, type Component } from "vue";
import ErrorBanner from "../../components/common/ErrorBanner.vue";
import { reportNavigation, type SettingsPageKey } from "../../utils/navigationDiagnostics";

const props = defineProps<{
  pageKey: SettingsPageKey;
  title: string;
  loader: () => Promise<{ default: Component }>;
}>();
const content = shallowRef<Component>();
const loading = ref(false);
const failed = ref(false);
const slow = ref(false);
let active = true;
let disposed = false;
let attempt = 0;
let ready: Component | undefined;
let slowTimer: ReturnType<typeof setTimeout> | undefined;

function clearSlowTimer() {
  clearTimeout(slowTimer);
  slowTimer = undefined;
}

async function load() {
  if (loading.value || content.value || disposed) return;
  const current = ++attempt;
  const started = window.performance.now();
  loading.value = true;
  failed.value = false;
  slow.value = false;
  clearSlowTimer();
  slowTimer = setTimeout(() => {
    if (current !== attempt || disposed) return;
    slow.value = true;
    reportNavigation(`settings_${props.pageKey}`, "load", "slow", window.performance.now() - started);
  }, 5000);
  try {
    const module = await props.loader();
    if (current !== attempt || disposed) return;
    ready = module.default;
    // 切走后只缓存模块；不要在隐藏页首次挂载表单并启动其请求/轮询。
    if (active) content.value = ready;
    reportNavigation(`settings_${props.pageKey}`, "load", "loaded", window.performance.now() - started);
  } catch {
    if (current !== attempt || disposed) return;
    failed.value = true;
    reportNavigation(`settings_${props.pageKey}`, "load", "failed", window.performance.now() - started);
  } finally {
    if (current === attempt && !disposed) {
      loading.value = false;
      clearSlowTimer();
    }
  }
}

onMounted(() => void load());
onActivated(() => {
  active = true;
  if (ready) content.value = ready;
});
onDeactivated(() => { active = false; });
onBeforeUnmount(() => {
  disposed = true;
  ++attempt;
  clearSlowTimer();
});
</script>

<template>
  <!-- 异步到达的内容首次挂载也必须收到 activated；部分页面以此启动可见态。 -->
  <keep-alive v-if="content"><component :is="content" /></keep-alive>
  <section v-else class="settings-page-state" :aria-label="title" :aria-busy="loading">
    <ErrorBanner
      v-if="failed"
      title="页面未能加载"
      detail="页面资源加载失败，可以重试或继续切换其他设置。"
      @retry="load"
    />
    <div v-else class="settings-page-skeleton" role="status" :aria-label="`正在加载${title}`">
      <div class="skeleton-line skeleton-heading" />
      <div class="skeleton-card"><div class="skeleton-line" /><div class="skeleton-line skeleton-short" /></div>
      <div class="skeleton-card"><div class="skeleton-line" /><div class="skeleton-line skeleton-short" /></div>
      <p v-if="slow" class="load-hint">仍在加载，你可以继续切换其他设置。</p>
    </div>
  </section>
</template>

<style scoped>
.settings-page-state { padding: var(--ip-spacing-6) 0; }
.settings-page-skeleton { display: flex; flex-direction: column; gap: var(--ip-spacing-6); }
.skeleton-card { display: flex; flex-direction: column; gap: var(--ip-spacing-4); padding: var(--ip-spacing-6); border: 1px solid var(--ip-color-border-default); border-radius: var(--ip-radius-lg); }
.skeleton-line { height: var(--ip-spacing-4); width: 80%; border-radius: var(--ip-radius-sm); background: linear-gradient(90deg, var(--ip-color-bg-tertiary) 25%, var(--ip-color-bg-secondary) 50%, var(--ip-color-bg-tertiary) 75%); background-size: 200% 100%; animation: settings-shimmer var(--ip-duration-skeleton) linear infinite; }
.skeleton-heading { width: 30%; height: var(--ip-spacing-6); }
.skeleton-short { width: 55%; }
.load-hint { margin: 0; font-size: var(--ip-text-body-sm-size); color: var(--ip-color-text-secondary); }
@keyframes settings-shimmer { to { background-position: -200% 0; } }
@media (prefers-reduced-motion: reduce) { .skeleton-line { animation: none; } }
</style>
