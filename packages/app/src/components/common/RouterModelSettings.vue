<script setup lang="ts">
import { computed, onActivated, onDeactivated, onUnmounted, ref, watch } from "vue";
import { useRouter } from "vue-router";
import { bridge } from "../../api/bridge";
import { msgOf, stripInvokePrefix } from "../../utils/errors";
import type { ModelProfile, ProjectRouterConfig, UserPreferences } from "../../types";
import GroupedSelect from "./GroupedSelect.vue";
import ErrorBanner from "./ErrorBanner.vue";

const props = defineProps<{
  projectId?: string;
  /** 通用页已有权威快照与写入代次守卫，复用以避免重复加载。 */
  globalProfileId?: string | null;
  saveGlobalProfile?: (id: string | null) => Promise<void>;
}>();
const router = useRouter();
const profiles = ref<ModelProfile[]>([]);
const config = ref<ProjectRouterConfig | null>(null);
const savedId = ref("");
const draftId = ref("");
const loaded = ref(false);
const loading = ref(false);
const saving = ref(false);
const loadError = ref("");
const saveError = ref("");
const saved = ref(false);
let request = 0;
let saveRequest = 0;
let editRevision = 0;
let disposed = false;

const dirty = computed(() => draftId.value !== savedId.value);
const inheritLabel = computed(() => props.projectId ? "使用系统默认" : "自动选择");
const profileLabel = (id: string | null) => !id ? "未配置" : profiles.value.find((p) => p.id === id)?.alias ?? "配置已删除";
const groups = computed(() => [{ label: "选择方式", items: [{ label: inheritLabel.value, value: "" }] }, {
  label: "模型配置", items: profiles.value.map((p) => ({ value: p.id, label: `${p.alias}（${p.provider} · ${p.model}）` })),
}]);
const missingDraft = computed(() => !!draftId.value && !profiles.value.some((p) => p.id === draftId.value));
const effectiveLabel = computed(() => {
  const c = config.value;
  if (!c) return "";
  if (c.source === "none") return "当前没有可用的 Router 模型，请先配置模型与 Agent。";
  const source = { project: "项目指定", global: "系统默认", member: "可用成员" }[c.source];
  return `当前频道配置：${profileLabel(c.effective_profile_id)} · ${source}`;
});

function edit(value: string) { draftId.value = value; editRevision++; saved.value = false; saveError.value = ""; }
function cancel() { edit(savedId.value); }

async function load() {
  if (saving.value) return;
  const token = ++request;
  const pid = props.projectId;
  const revision = editRevision;
  const preserveDraft = loaded.value && dirty.value;
  loading.value = true;
  loadError.value = "";
  try {
    // 读取失败与空目录分开呈现，避免把 IPC 错误误说成尚未配置。
    const [models, state] = await Promise.all([
      bridge.modelProfiles.list(),
      pid ? bridge.projects.getRouterConfig(pid) : props.globalProfileId !== undefined
        ? Promise.resolve({ router_model_profile_id: props.globalProfileId }) : bridge.preferences.get(),
    ]);
    if (disposed || token !== request || pid !== props.projectId) return;
    profiles.value = models;
    config.value = pid ? state as ProjectRouterConfig : null;
    const id = pid ? (state as ProjectRouterConfig).project_profile_id
      : props.globalProfileId !== undefined ? props.globalProfileId : (state as UserPreferences).router_model_profile_id;
    savedId.value = id ?? "";
    if (!preserveDraft && revision === editRevision) draftId.value = savedId.value;
    loaded.value = true;
  } catch (error) {
    if (token === request && !disposed) loadError.value = stripInvokePrefix(msgOf(error));
  } finally {
    if (token === request && !disposed) loading.value = false;
  }
}

async function save() {
  if (saving.value || loading.value || !loaded.value || loadError.value || !dirty.value || missingDraft.value) return;
  const pid = props.projectId;
  const id = draftId.value || null;
  const token = ++saveRequest;
  request++; // 旧刷新不能回填保存前的快照。
  saving.value = true;
  saveError.value = "";
  try {
    if (pid) {
      const next = await bridge.projects.setRouterModelProfile(pid, id);
      if (disposed || token !== saveRequest || pid !== props.projectId) return;
      config.value = next;
      savedId.value = next.project_profile_id ?? "";
    } else {
      if (props.saveGlobalProfile) await props.saveGlobalProfile(id);
      else await bridge.preferences.set("router_model_profile_id", id);
      if (disposed || token !== saveRequest || props.projectId) return;
      savedId.value = id ?? "";
    }
    draftId.value = savedId.value;
    saved.value = true;
  } catch (error) {
    if (!disposed && token === saveRequest) saveError.value = stripInvokePrefix(msgOf(error));
  } finally {
    if (!disposed && token === saveRequest) saving.value = false;
  }
}

watch(() => props.projectId, () => {
  saveRequest++;
  loaded.value = false;
  savedId.value = "";
  draftId.value = "";
  config.value = null;
  saved.value = false;
  saveError.value = "";
  saving.value = false;
  void load();
}, { immediate: true });
watch(() => props.globalProfileId, (id) => {
  if (props.projectId || !loaded.value || saving.value || id === undefined) return;
  const preserveDraft = dirty.value;
  savedId.value = id ?? "";
  if (!preserveDraft) draftId.value = savedId.value;
});
onActivated(() => { if (!loading.value) void load(); });
onDeactivated(() => { request++; loading.value = false; });
onUnmounted(() => { disposed = true; request++; saveRequest++; });
</script>

<template>
  <div class="router-model-settings">
    <div v-if="loading && loaded" class="router-refresh" role="progressbar" aria-label="正在刷新 Router 模型" />
    <p class="router-hint">Router 统一分派并推进项目任务。模型按项目指定、系统默认、发起 Agent 或可用成员的顺序选择。</p>
    <div v-if="loading && !loaded" class="router-skeleton" role="status" aria-label="正在加载 Router 模型"></div>
    <ErrorBanner v-if="loadError" variant="inline" title="Router 模型加载失败" :detail="loadError" retry-label="重试" @retry="load" />
    <template v-if="loaded">
      <GroupedSelect
        :model-value="draftId" :groups="groups" :disabled="saving || loading || !!loadError"
        :aria-label="projectId ? '项目 Router 模型配置' : '系统默认 Router 模型配置'"
        :placeholder="inheritLabel" :unmatched-label="missingDraft ? '配置已删除，请重新选择' : ''"
        @update:model-value="edit"
      />
      <p v-if="projectId" class="router-effective">{{ effectiveLabel }}</p>
      <p v-else class="router-effective">未指定时，使用发起 Agent 或可用成员的模型配置。</p>
      <p v-if="missingDraft" class="router-warning">引用的配置已删除，请选择现有模型配置或恢复默认。</p>
      <p v-if="profiles.length === 0" class="router-hint">还没有模型配置。先到模型设置添加配置，再到 Agent 设置创建项目成员。</p>
      <div class="router-links">
        <button type="button" class="btn-link" @click="router.push('/settings/models')">管理模型配置</button>
        <button v-if="profiles.length === 0 || config?.source === 'none'" type="button" class="btn-link" @click="router.push('/settings/agents')">管理 Agent</button>
      </div>
      <ErrorBanner v-if="saveError" variant="inline" title="Router 模型保存失败" :detail="saveError" :retry-label="null" />
      <div v-if="dirty" class="router-actions">
        <button type="button" class="btn-link" :disabled="saving" @click="cancel">取消</button>
        <button type="button" class="btn btn-primary btn-sm" :disabled="saving || loading || !!loadError || missingDraft" @click="save">{{ saving ? '保存中…' : '保存' }}</button>
      </div>
      <p v-else-if="saved" class="router-effective" role="status">已保存</p>
    </template>
  </div>
</template>

<style scoped>
.router-model-settings { position: relative; display: flex; flex-direction: column; gap: var(--ip-spacing-3); }
.router-hint, .router-effective, .router-warning { margin: 0; font-size: var(--ip-text-body-sm-size); line-height: var(--ip-line-height-relaxed); color: var(--ip-color-text-secondary); }
.router-effective { font-size: var(--ip-text-caption-size); }
.router-warning { color: var(--ip-danger-text); }
.router-links, .router-actions { display: flex; align-items: center; gap: var(--ip-spacing-3); }
.router-actions { justify-content: flex-end; }
.router-skeleton { height: var(--ip-spacing-8); border-radius: var(--ip-radius-md); background: linear-gradient(90deg, var(--ip-color-bg-tertiary), var(--ip-color-bg-secondary), var(--ip-color-bg-tertiary)); background-size: 200% 100%; animation: router-shimmer 1.5s linear infinite; }
.router-refresh { position: absolute; inset: 0 0 auto; height: 2px; background: var(--ip-primary-500); }
@keyframes router-shimmer { to { background-position: -200% 0; } }
@media (prefers-reduced-motion: reduce) { .router-skeleton { animation: none; } }
</style>
