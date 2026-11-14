<script setup lang="ts">
// AgentSettings.vue — 智能体设置（卡片展开内联编辑 + 顶部特殊新建卡片）
import { ref, computed, onMounted, onActivated, nextTick } from "vue";
import { useRoute, useRouter } from "vue-router";
import AgentForm from "../../components/agent/AgentForm.vue";
import ErrorBanner from "../../components/common/ErrorBanner.vue";
import EntityAvatar from "../../components/common/EntityAvatar.vue";
import ProviderIcon from "../../components/common/ProviderIcon.vue";
import KbDocumentList from "../../components/kb/KbDocumentList.vue";
import type { Agent, ProviderInfo } from "../../types";
import { bridge } from "../../api/bridge";
import { loadProviders, providerLabelOf } from "../../composables/useProviders";
import { useModelProfiles, profileById } from "../../composables/useModelProfiles";
import { useAgentStore } from "../../stores/agent";
import { msgOf, stripInvokePrefix } from "../../utils/errors";

const store = useAgentStore();
// 单一数据源：直接从 Pinia store 派生，避免本地 ref 与 store 不一致；
// 管理页只列用户常规 agent（批 P1-1：ephemeral/router 系统实体不进配置面）
const agents = computed<Agent[]>(() => store.visibleAgents);
const loading = ref(true);
// 列表加载失败（UI-2 批次二 2/3）：失败 ≠ 空——与空态引导互斥可区分
const loadError = ref<string | null>(null);

// 展开编辑的 agent id（null = 全部收起）；isCreating = 新建卡片展开态
const expandedEditId = ref<string | null>(null);
const isCreating = ref(false);
const configReloading = ref(new Set<string>());
const configReloadErrors = ref(new Map<string, string>());
let configReloadGeneration = 0;

/** 只刷新后端配置状态；保留卡片实例与 AgentForm 内的编辑草稿。 */
async function reloadConfig(id: string) {
  if (configReloading.value.has(id)) return;
  const generation = ++configReloadGeneration;
  const startingList = store.list;
  configReloading.value.add(id);
  configReloadErrors.value.delete(id);
  try {
    const refreshed = await bridge.agents.list();
    // 较新的重载/保存，以及其它入口更新的列表，均不得被旧读取快照覆盖。
    if (generation === configReloadGeneration && store.list === startingList) store.list = refreshed;
  } catch (e) {
    if (generation === configReloadGeneration && store.list === startingList) {
      configReloadErrors.value.set(id, stripInvokePrefix(msgOf(e)));
    }
  } finally {
    configReloading.value.delete(id);
  }
}

async function loadAgents() {
  configReloadGeneration += 1;
  loadError.value = null;
  loading.value = true;
  try {
    await store.load(true);
    await applyDeepLinkEdit();
  } catch (e) {
    console.error("加载 Agent 列表失败:", e);
    loadError.value = stripInvokePrefix(msgOf(e));
  } finally {
    loading.value = false;
  }
}

// ---- 深链点转（ChatHeader agent 名 → /settings/agents?edit=<id>）----
// 展开对应编辑卡并滚入视野。SettingsLayout 的 router-view 带 keep-alive：
// 首访走 onMounted→loadAgents 完成后消费；二次进入（组件已缓存）走 onActivated。
// query 一次性消费（replace 抹掉），停留本页再切走不会反复展开。
const route = useRoute();
const router = useRouter();
async function applyDeepLinkEdit() {
  const editId = route.query.edit;
  if (typeof editId !== "string" || !editId) return;
  router.replace({ query: { ...route.query, edit: undefined } });
  expandedEditId.value = editId;
  await nextTick();
  document
    .querySelector(`[data-agent-card="${CSS.escape(editId)}"]`)
    ?.scrollIntoView({ block: "center", behavior: "smooth" });
}
onActivated(() => { void applyDeepLinkEdit(); });

onMounted(loadAgents);
onMounted(async () => { providerList.value = await loadProviders(); });
onMounted(() => { void loadModelProfiles(); });

function toggleEdit(agent: Agent) {
  isCreating.value = false; // 编辑时收起新建
  expandedEditId.value = expandedEditId.value === agent.id ? null : agent.id;
}

/** 新建卡片：点击展开/合上，合上即取消（仿侧边栏新建对话的入口模式） */
function toggleNew() {
  expandedEditId.value = null;
  isCreating.value = !isCreating.value;
}

function onSaved(_agent: Agent) {
  isCreating.value = false;
  expandedEditId.value = null;
  loadAgents(); // loadAgents 内部调用 store.load(true)，同步侧栏/项目选择器
}

function onCancel() {
  isCreating.value = false;
  expandedEditId.value = null;
}

// 删除失败状态（UI-2：条目级 inline 反馈；key=agent.id 使错误贴身对应卡片）
const deleteError = ref<{ id: string; msg: string } | null>(null);

async function onDelete(agent: Agent) {
  try {
    await bridge.agents.delete(agent.id);
    deleteError.value = null;
    isCreating.value = false;
    expandedEditId.value = null;
    await loadAgents();
  } catch (e) {
    console.error("删除 Agent 失败:", e);
    // e.message 形如 "受抚养的会话存在（…）"——直传后端原因（三段式：标题+原因）
    deleteError.value = { id: agent.id, msg: e instanceof Error ? e.message : String(e) };
  }
}

// Provider 显示名走目录（单一真相源；未收录名回退原文）。与 AgentForm 共享缓存。
const providerList = ref<ProviderInfo[]>([]);
const providerLabel = (name: string) => providerLabelOf(providerList.value, name);

// 模型配置实体（ModelProfile Phase 2 批 1）：身份胶囊解析别名用，与设置-模型页共享缓存
const { profiles, loadModelProfiles } = useModelProfiles();

/** 身份胶囊首段（2026-09-09 拍板：别名 + logo+模型名，厂商文字名退役）：
 *  引用 → 实体别名；legacy 行 → 厂商显示名（无别名可显，老形态降级） */
function aliasOf(agent: Agent): string {
  if (!agent.model_profile_id) return providerLabel(agent.provider);
  return profileById(profiles.value, agent.model_profile_id)?.alias ?? "配置已删";
}
/** 悬空引用（profile 已删，删除守卫正常会拦——兜底诚实标注，danger 色） */
function aliasDangling(agent: Agent): boolean {
  return !!agent.model_profile_id
    && !profileById(profiles.value, agent.model_profile_id);
}
</script>

<template>
  <div class="settings-content-inner">
    <div class="content-header">
      <div class="content-heading">
        <h2 class="content-title">智能体</h2>
        <span class="content-en">AGENTS</span>
      </div>
    </div>

    <div class="agent-list">
      <!-- 新建智能体（列表第一条特殊卡片，虚线边框，仿侧边栏「新建对话」） -->
      <div class="agent-card new-card" :class="{ expanded: isCreating }" @click="toggleNew">
        <div class="card-top">
          <div class="card-body">
            <div class="card-name-row">
              <svg class="new-plus" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                <line x1="12" y1="5" x2="12" y2="19" /><line x1="5" y1="12" x2="19" y2="12" />
              </svg>
              <span class="card-name new-name">新建智能体</span>
            </div>
            <div class="card-meta-row">
              <span class="new-hint">创建一个新的智能体…</span>
            </div>
          </div>
          <svg class="card-chevron" :class="{ rotated: isCreating }" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="9 18 15 12 9 6" />
          </svg>
        </div>
        <div v-if="isCreating" class="expand-panel" @click.stop>
          <AgentForm :agent="null" @saved="onSaved" @cancel="onCancel" @delete="onDelete" />
        </div>
      </div>

      <!-- 分隔线 -->
      <div class="list-divider"></div>

      <!-- agent 列表 -->
      <div
        v-for="agent in agents"
        :key="agent.id"
        class="agent-card"
        :class="{ expanded: expandedEditId === agent.id }"
        :data-agent-card="agent.id"
        @click="toggleEdit(agent)"
      >
        <div class="card-top">
          <!-- 卡片头像与全 App 同渲染链（用户图 → 默认头像 → 名字渐变首字，
               链路内置于 EntityAvatar，2026-08-22 全语境统一）——
               表单里传完头像、此处立见 -->
          <EntityAvatar class="card-avatar" :name="agent.name" :image="agent.avatar" size="lg" />
          <div class="card-body">
            <div class="card-name-row">
              <span class="card-name">{{ agent.name }}</span>
            </div>
            <div class="card-meta-row">
              <!-- 身份胶囊（2026-09-09）：别名（实体人话名 / legacy 行降级显厂商名，
                   纯文本）+ 模型 tag（厂商 glyph + 模型名 mono）；悬空引用 danger
                   如实标注；agent.yaml 徽章已撤（编辑表单工作区行仍有兜底展示） -->
              <span class="card-alias" :class="{ 'card-alias--dangling': aliasDangling(agent) }">{{ aliasOf(agent) }}</span>
              <span class="card-model">
                <ProviderIcon :name="agent.provider" :size="12" />
                <span class="card-model-name">{{ agent.model || "未设模型" }}</span>
              </span>
              <span v-if="!agent.has_api_key" class="card-tag card-tag-warn">未配置 Key</span>
              <span v-if="agent.config_issue" class="card-tag card-tag-danger" :title="agent.config_issue.message">配置不可用</span>
            </div>
            <ErrorBanner
              v-if="deleteError?.id === agent.id"
              variant="inline"
              title="删除失败"
              :detail="deleteError.msg"
              @retry="onDelete(agent)"
            />
          </div>
          <svg class="card-chevron" :class="{ rotated: expandedEditId === agent.id }" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="9 18 15 12 9 6" />
          </svg>
        </div>

        <!-- 展开态：编辑表单 + 知识库 -->
        <div v-if="expandedEditId === agent.id" class="expand-panel" @click.stop>
          <AgentForm
            :agent="agent"
            :config-reloading="configReloading.has(agent.id)"
            :config-reload-error="configReloadErrors.get(agent.id)"
            @reload-config="reloadConfig(agent.id)"
            @saved="onSaved" @cancel="onCancel" @delete="onDelete"
          />

          <!-- 知识库（caption 区段，无嵌套框） -->
          <div class="region">
            <span class="region-title">知识库</span>
            <KbDocumentList scope="agent" :owner-id="agent.id" flat />
          </div>
        </div>
      </div>

      <div v-if="loading && !agents.length" class="loading-state">加载中...</div>
      <ErrorBanner
        v-else-if="loadError"
        variant="banner"
        title="Agent 列表加载失败"
        :detail="loadError"
        retry-label="重试"
        @retry="loadAgents"
      />
      <div v-else-if="agents.length === 0" class="empty-hint">还没有其他智能体，点上方「新建智能体」创建</div>
    </div>
  </div>
</template>

<style scoped>
.settings-content-inner { flex: 1; display: flex; flex-direction: column; padding: 0; min-height: 0; }

.content-header {
  display: flex; align-items: center;
  padding: var(--ip-spacing-5) var(--ip-spacing-7) 0; flex-shrink: 0; height: 72px;
  border-bottom: 1px solid var(--ip-color-border-default);
}
.content-title {
  position: relative;
  font-size: var(--ip-text-h3-size); font-weight: var(--ip-font-weight-semibold);
  color: var(--ip-color-text-primary); margin: 0;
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
.content-heading { display: flex; align-items: baseline; gap: var(--ip-spacing-3); }
.content-en { font-family: var(--ip-font-mono); font-size: var(--ip-text-micro-size); letter-spacing: 0.2em; color: var(--ip-accent-dsh); }

/* ===== 列表 ===== */
.agent-list {
  flex: 1; overflow-y: auto; padding: var(--ip-spacing-5) var(--ip-spacing-7) var(--ip-spacing-6);
  display: flex; flex-direction: column; gap: var(--ip-spacing-2); min-height: 0;
}

/* ===== 卡片 ===== */
.agent-card {
  padding: 14px var(--ip-spacing-4);
  background-color: var(--ip-color-bg-secondary);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-lg);
  cursor: pointer;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.agent-card:hover {
  border-color: var(--ip-primary-300);
  box-shadow: var(--ip-shadow-sm);
}
.agent-card.expanded {
  border-color: var(--ip-primary-400);
  box-shadow: var(--ip-shadow-sm);
}

/* 新建卡片（虚线，仿侧边栏新建对话） */
.new-card {
  border: 1px dashed var(--ip-color-border-default);
  background-color: transparent;
}
.new-card:hover {
  border-color: var(--ip-primary-400);
  background-color: var(--ip-color-bg-tertiary);
}
.new-card.expanded {
  border-style: solid;
  border-color: var(--ip-primary-400);
  background-color: var(--ip-color-bg-secondary);
}

/* 分隔线 */
.list-divider {
  height: 1px;
  background-color: var(--ip-color-border-default);
  margin: 2px 4px;
}

.card-top {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-3);
  cursor: pointer;
}

/* 卡片头像（EntityAvatar lg=36px 圆形；头像行样式自持于组件，这里只管占位间距） */
.card-avatar {
  flex-shrink: 0;
}
/* 新建卡：内联 + 图标（仿侧栏「新建对话」，无填充图标盒） */
.new-plus {
  flex-shrink: 0;
  color: var(--ip-color-primary-tint-text);
}

.card-body {
  flex: 1; min-width: 0;
  display: flex; flex-direction: column; gap: 3px;
}

.card-name-row { display: flex; align-items: center; gap: var(--ip-spacing-1_5); }
.card-name {
  font-size: var(--ip-text-body-sm-size);
  font-weight: var(--ip-font-weight-semibold);
  color: var(--ip-color-text-primary);
}
.new-name { color: var(--ip-color-primary-tint-text); }
.new-hint { font-size: var(--ip-text-caption-size); color: var(--ip-color-text-tertiary); padding-left: 22px; }

.card-meta-row {
  display: flex; align-items: center; gap: var(--ip-spacing-1_5);
  font-size: var(--ip-text-caption-size);
  /* 行高锚定 18px = tag 高：别名文本行盒与固定高 tag 严格同盒居中。
     勿删——全局行高 1.6（≈19.2px 分数高）与固定高 tag 混排会产生半像素错位 */
  line-height: 18px;
  color: var(--ip-color-text-secondary);
}

/* 身份胶囊首段：别名（实体人话名，legacy 行降级显厂商名）；悬空引用 danger */
.card-alias {
  flex-shrink: 0;
  max-width: 200px;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  font-weight: var(--ip-font-weight-medium);
  color: var(--ip-color-text-secondary);
}
.card-alias--dangling { color: var(--ip-danger-text); }

/* 次段：模型 tag（厂商 glyph + 模型名 mono）——胶囊形态与 card-tag 同族同高，
   与别名文本行垂直居中对齐；窄屏让位省略（内层 min-width:0 吃收缩） */
.card-model {
  display: inline-flex; align-items: center; gap: 4px;
  min-width: 0; flex-shrink: 1;
  height: 18px; padding: 0 7px 0 var(--ip-spacing-1_5);
  border-radius: var(--ip-radius-full);
  background-color: var(--ip-color-bg-tertiary);
  color: var(--ip-color-text-tertiary);
}
.card-model-name {
  min-width: 0;
  /* 行高压平（文字盒=字号）：继承的 1.6 行高会把 flex 居中顶偏，压平后才是真居中 */
  line-height: 1;
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  font-family: var(--ip-font-mono);
  font-size: var(--ip-text-micro-size);
}

.card-tag {
  flex-shrink: 0;
  font-size: var(--ip-text-micro-size); color: var(--ip-color-text-tertiary);
  background: var(--ip-color-bg-tertiary);
  padding: 0 var(--ip-spacing-1_5); line-height: 18px;
  border-radius: var(--ip-radius-full);
}
.card-tag-warn { color: var(--ip-warning-text); background: var(--ip-warning-bg); }
.card-tag-danger { color: var(--ip-danger-text); background: var(--ip-danger-bg); }

.card-chevron {
  flex-shrink: 0;
  color: var(--ip-color-text-disabled);
  transition: transform var(--ip-duration-fast) var(--ip-ease-out);
}
.card-chevron.rotated {
  transform: rotate(90deg);
  color: var(--ip-primary-600);
}

.card-desc {
  margin: var(--ip-spacing-2) 0 0 var(--ip-spacing-12);
  font-size: var(--ip-text-caption-size);
  color: var(--ip-color-text-tertiary);
  line-height: 1.5;
}
.card-workspace {
  margin: 4px 0 0 var(--ip-spacing-12);
  font-size: var(--ip-text-caption-size);
  color: var(--ip-color-text-disabled);
  overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  font-family: var(--ip-font-mono);
}

/* ===== 展开面板（编辑表单 + 知识库） ===== */
.expand-panel {
  margin-top: var(--ip-spacing-3);
  padding-top: var(--ip-spacing-3);
  border-top: 1px solid var(--ip-color-border-default);
}

/* 区段（知识库等，caption 标题 + 留白，无嵌套框） */
.region {
  margin-top: 18px;
  display: flex;
  flex-direction: column;
  gap: var(--ip-spacing-2);
}
.region-title {
  font-size: var(--ip-text-caption-size);
  font-weight: var(--ip-font-weight-semibold);
  color: var(--ip-color-text-tertiary);
  letter-spacing: 0.02em;
}

/* ===== 状态 ===== */
.loading-state { padding: var(--ip-spacing-5); text-align: center; color: var(--ip-color-text-tertiary); font-size: var(--ip-text-body-sm-size); }
.empty-hint { padding: var(--ip-spacing-4) var(--ip-spacing-3); text-align: center; font-size: var(--ip-text-caption-size); color: var(--ip-color-text-tertiary); }
</style>
