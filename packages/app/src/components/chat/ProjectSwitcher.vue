<script setup lang="ts">
// ProjectSwitcher.vue — 侧栏顶部的「项目空间胶囊」
// 左侧名称区（主题色圆点 + 当前空间名，scoped 点击直达项目详情页）+ 右侧
// 动作钮（⇄ 切换空间开菜单 / 快速新建 / 管理）——显示/切换/管理三动作三入口。
// 开关态（isOpen）与快速新建表单态内部自持；select / create / manage / open
// 通过 emit 上交 Sidebar 处理。
import { ref, computed, nextTick, useId } from "vue";
import { TASK_SCOPE } from "../../stores/project";
import { useEscapeStack } from "../../composables/useEscapeStack";
import { useClickOutside } from "../../composables/useClickOutside";
import { Folder, FolderPlus, List } from "@lucide/vue";
import type { Project } from "../../types";

const props = defineProps<{
  currentProjectName: string;
  /** 当前选中的项目空间（null = 散落会话）；用于高亮菜单中的当前项 */
  scopeProjectId: string | null;
  projects: Project[];
  /** 侧栏收起态变体：胶囊整行换成单图标钮，切换菜单改为向右弹（rail 模式） */
  collapsed?: boolean;
}>();

const emit = defineEmits<{
  select: [id: string | null];
  create: [name: string];
  manage: [];
  /** 项目名点击 → 打开项目详情页（散落态按钮 disabled，本 emit 不触发） */
  open: [id: string];
}>();

const isOpen = ref(false);
const isScoped = computed(() => props.scopeProjectId !== null);
const wrapRef = ref<HTMLElement | null>(null);
const menuRef = ref<HTMLElement | null>(null);
const triggerRef = ref<HTMLButtonElement | null>(null);
const createTriggerRef = ref<HTMLButtonElement | null>(null);
const menuCreateTriggerRef = ref<HTMLButtonElement | null>(null);
const menuId = useId();

function closeMenu(returnFocus = false) {
  isOpen.value = false;
  creating.value = false;
  newName.value = "";
  if (returnFocus) triggerRef.value?.focus();
}
async function openMenu(edge?: "first" | "last") {
  isOpen.value = true;
  await nextTick();
  if (!isOpen.value) return;
  const buttons = menuRef.value?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)");
  const target = edge
    ? buttons?.[edge === "last" ? buttons.length - 1 : 0]
    : menuRef.value?.querySelector<HTMLButtonElement>(".switcher-item.active") ?? buttons?.[0];
  target?.focus();
}
function toggleMenu() {
  if (isOpen.value) closeMenu();
  else void openMenu();
}
function onTriggerKeydown(event: KeyboardEvent) {
  if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
  event.preventDefault();
  void openMenu(event.key === "ArrowUp" ? "last" : "first");
}
function onMenuKeydown(event: KeyboardEvent) {
  if ((event.target as HTMLElement).matches("input, textarea, [contenteditable=true]")) return;
  if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
  const buttons = [...(menuRef.value?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)") ?? [])];
  if (!buttons.length) return;
  event.preventDefault();
  const index = buttons.indexOf(document.activeElement as HTMLButtonElement);
  const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1
    : (index + (event.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
  buttons[next].focus();
}
function onFocusout(event: FocusEvent) {
  if (!isOpen.value) return; // 胶囊内联创建是编辑表单，失焦不能丢弃名称草稿。
  if (event.relatedTarget) {
    if (!wrapRef.value?.contains(event.relatedTarget as Node)) closeMenu();
    return;
  }
  void nextTick(() => { if (isOpen.value && !wrapRef.value?.contains(document.activeElement)) closeMenu(); });
}

function onSelect(id: string | null) {
  closeMenu(true);
  emit("select", id);
}

function onManage() {
  closeMenu();
  emit("manage");
}

/** 名称区点击 → 项目详情页（散落态按钮 disabled，防御性兜底） */
function onOpenDetail() {
  if (!props.scopeProjectId) return;
  if (props.scopeProjectId === TASK_SCOPE) return; // 虚拟空间无详情页
  emit("open", props.scopeProjectId);
}

// ---- 快速新建（UX #1）：+ 钮把胶囊整行原地替换为迷你表单，纯名字创建 ——
// 完整字段（图标/工作区/主题色）留给项目列表页
const creating = ref(false);
const newName = ref("");
const nameInput = ref<HTMLInputElement | null>(null);

async function startCreate() {
  isOpen.value = false;
  creating.value = true;
  newName.value = "";
  await nextTick();
  nameInput.value?.focus();
}
/** 收起态菜单内快速新建（2026-09-01 菜单头部入口）：不关菜单——表单在头部
 *  下方原地展开，列表照常可见可点；与 startCreate（关菜单、胶囊整行换表单）
 *  是同一动作的两个入口形态，共用 creating/newName/nameInput 状态 */
async function startCreateInMenu() {
  creating.value = true;
  newName.value = "";
  await nextTick();
  nameInput.value?.focus();
}
function cancelCreate() {
  const inMenu = props.collapsed && isOpen.value;
  creating.value = false;
  newName.value = "";
  void nextTick(() => { (inMenu ? menuCreateTriggerRef.value : createTriggerRef.value)?.focus(); });
}
function confirmCreate() {
  const name = newName.value.trim();
  if (!name) return;
  creating.value = false;
  newName.value = "";
  // 收起态表单在菜单内：确认即收场（创建方会切空间回首页，菜单留着遮视野）
  if (props.collapsed) isOpen.value = false;
  emit("create", name);
}
useEscapeStack(() => { if (creating.value) cancelCreate(); else closeMenu(true); }, () => isOpen.value || creating.value);
useClickOutside(wrapRef, () => closeMenu(), () => isOpen.value, { capture: true });
</script>

<template>
  <!-- 项目空间胶囊（position:relative 是切换菜单向下/向右弹出的锚点） -->
  <div ref="wrapRef" class="project-capsule" :class="{ collapsed }" @focusout="onFocusout">
    <!-- 快速新建：整行原地替换为迷你表单（纯名字，Enter 确认 / Esc 取消）。
         收起态不在此渲染（胶囊只剩单图标钮）——表单收进菜单头部下方（见 nav 内） -->
    <div v-if="creating && !collapsed" class="switcher-create">
      <input
        ref="nameInput"
        v-model="newName"
        class="create-input"
        type="text"
        placeholder="项目名称"
        maxlength="60"
        @keydown.enter.prevent="confirmCreate"
      />
      <div class="create-actions">
        <button class="create-btn" :disabled="!newName.trim()" title="创建" @click="confirmCreate">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12" /></svg>
        </button>
        <button class="create-btn" title="取消" @click="cancelCreate">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18" /><line x1="6" y1="6" x2="18" y2="18" /></svg>
        </button>
      </div>
    </div>

    <template v-else>
      <template v-if="!collapsed">
        <!-- 左侧：当前空间名纯展示——scoped 点击直达项目详情页（轨迹/台账/
             设置），散落态置灰不可点。「看项目」与「切空间」是两个动作，不混一个入口 -->
        <button
          class="proj-name"
          :class="{ scoped: isScoped }"
          :disabled="!isScoped"
          :title="scopeProjectId === TASK_SCOPE ? '定时任务：定时执行的任务会话' : isScoped ? `${currentProjectName}——点击查看项目详情` : '散落会话：不属于任何项目的会话'"
          @click="onOpenDetail"
        >
          <!-- 圆点（scoped=主色，散落=灰点；头像/主题色功能已移除，纯状态标记） -->
          <span class="item-dot" :class="{ muted: !isScoped }" />
          <span class="switcher-name">{{ currentProjectName }}</span>
        </button>

        <!-- 右侧：动作钮（⇄ 切换空间 / 快速新建 / 管理）——对集合的操作外置，不藏进菜单 -->
        <div class="capsule-actions">
          <button
            ref="triggerRef"
            class="capsule-btn"
            :class="{ 'switcher-open': isOpen }"
            title="切换项目空间"
            aria-haspopup="menu"
            :aria-expanded="isOpen"
            :aria-controls="menuId"
            @click="toggleMenu"
            @keydown="onTriggerKeydown"
          >
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polyline points="17 1 21 5 17 9" />
              <path d="M3 11V9a4 4 0 0 1 4-4h14" />
              <polyline points="7 23 3 19 7 15" />
              <path d="M21 13v2a4 4 0 0 1-4 4H3" />
            </svg>
          </button>
          <button ref="createTriggerRef" class="capsule-btn" title="快速新建项目" @click="startCreate">
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <line x1="12" y1="5" x2="12" y2="19" /><line x1="5" y1="12" x2="19" y2="12" />
            </svg>
          </button>
          <button class="capsule-btn" title="管理项目" @click="onManage">
            <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <line x1="8" y1="6" x2="21" y2="6" /><line x1="8" y1="12" x2="21" y2="12" /><line x1="8" y1="18" x2="21" y2="18" />
              <line x1="3" y1="6" x2="3.01" y2="6" /><line x1="3" y1="12" x2="3.01" y2="12" /><line x1="3" y1="18" x2="3.01" y2="18" />
            </svg>
          </button>
        </div>
      </template>

      <!-- 收起态：单图标钮（Folder），切换菜单改为向右弹（.switcher-menu.collapsed
           变体）。快速新建/管理在收起态不可达（已知边界，后续迭代再补菜单项）；
           「看项目详情」同样收进菜单流（选空间后从别处进详情） -->
      <button
        v-else
        ref="triggerRef"
        class="switcher-rail-btn"
        :class="{ 'switcher-open': isOpen }"
        :title="`项目空间：${currentProjectName}——点击切换`"
        aria-haspopup="menu"
        :aria-expanded="isOpen"
        :aria-controls="menuId"
        @click="toggleMenu"
        @keydown="onTriggerKeydown"
      >
        <Folder :size="18" />
      </button>
    </template>

    <!-- 切换菜单（向下弹出）与遮罩必须在 .project-capsule 内部：
         菜单 absolute 的锚是 capsule（position:relative），放组件根级兄弟位置时
         会锚到 .sidebar 上（真机事故：top:calc(100%+6px) 参照整个侧边栏高度，
         菜单弹到视口外——「点了没反应」的真正根因）。开合用 class 驱动（open）
         + CSS transition，不走 <Transition>+v-if 插拔（首开不挂载，见前 commit） -->
    <div class="switcher-overlay" :class="{ open: isOpen }" @click="closeMenu()" />
    <nav :id="menuId" ref="menuRef" class="switcher-menu" :class="{ open: isOpen, collapsed }" role="menu" aria-label="切换项目空间" :aria-hidden="!isOpen || undefined" :inert="!isOpen" @keydown="onMenuKeydown">
      <!-- 收起态头部：把展开态胶囊上的「快速新建 / 项目列表」两入口收进来
           （用户拍板 2026-09-01——收起态胶囊只剩单图标钮，对集合的操作回归
           菜单头部）。sticky：列表滚长时头部吸附在菜单顶 -->
      <div v-if="collapsed" class="switcher-menu-header">
        <span class="menu-header-label">项目空间</span>
        <div class="menu-header-actions">
          <button ref="menuCreateTriggerRef" role="menuitem" class="menu-action-btn" title="快速新建项目" @click="startCreateInMenu">
            <FolderPlus :size="15" />
          </button>
          <button role="menuitem" class="menu-action-btn" title="项目列表" @click="onManage">
            <List :size="15" />
          </button>
        </div>
      </div>

      <!-- 菜单内迷你表单（与胶囊表单同款 markup/class，二选一渲染共用 nameInput
           ref；表单展开时列表照常可见可点，点列表项即放弃输入） -->
      <div v-if="collapsed && creating" class="switcher-create menu-create-row">
        <input
          ref="nameInput"
          v-model="newName"
          class="create-input"
          type="text"
          placeholder="项目名称"
          maxlength="60"
          @keydown.enter.prevent="confirmCreate"
        />
        <div class="create-actions">
          <button class="create-btn" :disabled="!newName.trim()" title="创建" @click="confirmCreate">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12" /></svg>
          </button>
          <button class="create-btn" title="取消" @click="cancelCreate">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><line x1="18" y1="6" x2="6" y2="18" /><line x1="6" y1="6" x2="18" y2="18" /></svg>
          </button>
        </div>
      </div>

      <div class="switcher-list">
        <button role="menuitem" class="switcher-item" :class="{ active: !isScoped }" @click="onSelect(null)">
          <span class="item-mark"><span class="item-dot muted" /></span>
          <span class="item-name">散落会话</span>
          <svg v-if="!isScoped" class="item-check" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="20 6 9 17 4 12" />
          </svg>
        </button>
        <!-- 定时任务虚拟空间（0.9.20）：列表 = 全部任务载体会话。mark 形态与
             散落同款 muted dot（同为非项目虚拟空间，视觉归族；辨识靠名字） -->
        <button role="menuitem" class="switcher-item" :class="{ active: scopeProjectId === TASK_SCOPE }" @click="onSelect(TASK_SCOPE)">
          <span class="item-mark"><span class="item-dot muted" /></span>
          <span class="item-name">定时任务</span>
          <svg v-if="scopeProjectId === TASK_SCOPE" class="item-check" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round">
            <polyline points="20 6 9 17 4 12" />
          </svg>
        </button>
        <template v-if="projects.length">
          <div class="switcher-sep" />
          <button
            v-for="p in projects"
            :key="p.id"
            role="menuitem"
            class="switcher-item"
            :class="{ active: scopeProjectId === p.id }"
            @click="onSelect(p.id)"
          >
            <span class="item-mark"><span class="item-dot" /></span>
            <span class="item-name">{{ p.name }}</span>
            <svg v-if="scopeProjectId === p.id" class="item-check" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round">
              <polyline points="20 6 9 17 4 12" />
            </svg>
          </button>
        </template>
      </div>
    </nav>
  </div>
</template>

<style scoped>
/* ===== 项目空间胶囊：单行「左内容 + 右按钮」，单根组件（菜单/遮罩在 capsule 内，
   absolute 锚定 capsule）。样式自持——不依赖父级 scoped CSS ===== */
.project-capsule {
  position: relative; /* 切换菜单向下弹出的定位锚 */
  display: flex;
  align-items: stretch;
  gap: 4px;
}

/* 左侧名称区：当前空间名 + 圆点（纯展示，scoped 可点去详情页） */
.proj-name {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-2);
  flex: 1;
  min-width: 0;
  padding: 7px var(--ip-spacing-2_5);
  border: none;
  background: none;
  cursor: pointer;
  font-family: inherit;
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-secondary);
  border-radius: var(--ip-radius-md);
  line-height: 1;
  transition: background-color var(--ip-duration-fast) var(--ip-ease-out);
}
.proj-name:hover {
  background-color: var(--ip-color-bg-sidebar-item-hover);
  color: var(--ip-color-text-primary);
}
/* 选中某项目时，名称提亮（轻微强调当前空间，区别于散落会话） */
.proj-name.scoped .switcher-name { color: var(--ip-color-text-primary); }
/* 散落态：置灰不可点（无 hover 反馈，名称按钮 disabled） */
.proj-name:disabled {
  cursor: default;
  color: var(--ip-color-text-tertiary);
}
.proj-name:disabled:hover {
  background: none;
  color: var(--ip-color-text-tertiary);
}

.switcher-name {
  flex: 1;
  min-width: 0;
  font-weight: var(--ip-font-weight-medium);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.item-dot {
  width: 8px;
  height: 8px;
  flex-shrink: 0;
  border-radius: 50%;
  background-color: var(--ip-primary-500);
}
.item-dot.muted {
  background-color: var(--ip-color-text-tertiary);
}

/* 右侧动作钮 */
.capsule-actions {
  display: flex;
  gap: 2px;
  flex-shrink: 0;
}
.capsule-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 30px;
  border: none;
  border-radius: var(--ip-radius-md);
  color: var(--ip-color-text-tertiary);
  background: none;
  cursor: pointer;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.capsule-btn:hover {
  background-color: var(--ip-color-bg-sidebar-item-hover);
  color: var(--ip-primary-600);
}
/* ⇄ 钮展开态 = 选中底色（与会话选中项同款），表明菜单处于打开 */
.capsule-btn.switcher-open {
  background-color: var(--ip-color-bg-sidebar-item-active);
  color: var(--ip-primary-600);
}

/* ===== 收起态（rail）：胶囊整行换成单图标钮 =====
   样式自持（与 Sidebar .btn-icon 同规格 36px，但不依赖父级 scoped CSS——
   组件内部元素吃不到父级 scoped 选择器）；capsule 撑满 rail 内容宽并居中，
   让菜单锚（capsule 右缘 + 8px）整好跨出 56px 侧栏右缘 */
.project-capsule.collapsed {
  align-self: stretch;
  justify-content: center;
}

.switcher-rail-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 36px;
  height: 36px;
  flex-shrink: 0;
  border: none;
  border-radius: var(--ip-radius-md);
  background: none;
  cursor: pointer;
  color: var(--ip-color-text-secondary);
  transition: background-color var(--ip-duration-fast) var(--ip-ease-out),
    color var(--ip-duration-fast) var(--ip-ease-out);
}
.switcher-rail-btn:hover {
  background-color: var(--ip-color-bg-sidebar-item-hover);
  color: var(--ip-primary-600);
}
/* 展开态 = 选中底色（与 ⇄ 钮开关态同款），表明菜单处于打开 */
.switcher-rail-btn.switcher-open {
  background-color: var(--ip-color-bg-sidebar-item-active);
  color: var(--ip-color-text-primary);
}

/* ===== 快速新建内联表单（UX #1）：替换胶囊整行 ===== */
.switcher-create {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-1_5);
  flex: 1;
  min-width: 0;
  padding: 5px var(--ip-spacing-2);
  border: 1px solid var(--ip-primary-400);
  border-radius: var(--ip-radius-md);
  background: var(--ip-color-bg-primary);
}
.create-input {
  flex: 1;
  min-width: 0;
  border: none;
  background: none;
  outline: none;
  font-family: inherit;
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-primary);
  padding: 0;
}
/* 键盘焦点环（outline:none 的替代——无障碍基线 ⑨） */
.create-input:focus-visible {
  outline: 2px solid var(--ip-primary-500);
  outline-offset: 2px;
}
.create-input::placeholder { color: var(--ip-color-text-tertiary); }
.create-actions { display: flex; gap: 2px; flex-shrink: 0; }
.create-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 22px;
  height: 22px;
  border: none;
  border-radius: var(--ip-radius-sm);
  background: none;
  color: var(--ip-color-text-tertiary);
  cursor: pointer;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.create-btn:hover { background-color: var(--ip-color-bg-sidebar-item-hover); color: var(--ip-primary-600); }
.create-btn:disabled { opacity: 0.4; cursor: not-allowed; }
.create-btn:disabled:hover { background: none; color: var(--ip-color-text-tertiary); }

/* ===== 切换菜单（向下弹出，锚 .project-capsule）。
   开合 = .open class 切换 visibility/opacity/transform（常驻 DOM，不插拔）：
   overlay 关态必须完全不可交互，菜单关态藏出无障碍树 ===== */
.switcher-overlay {
  position: fixed;
  inset: 0;
  z-index: var(--ip-z-dropdown);
  opacity: 0;
  visibility: hidden;
  pointer-events: none;
  transition: opacity var(--ip-duration-fast) var(--ip-ease-out);
}
.switcher-overlay.open {
  opacity: 1;
  visibility: visible;
  pointer-events: auto;
}

.switcher-menu {
  position: absolute;
  top: calc(100% + 6px);
  left: 0;
  right: 0;
  z-index: calc(var(--ip-z-dropdown) + 1);
  padding: 0;
  background-color: var(--ip-color-bg-elevated);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-lg);
  box-shadow: var(--ip-shadow-lg);
  max-height: min(320px, 48vh);
  overflow-y: auto;
  /* 关态：藏出视口 + 无障碍树 + 不可交互（与 .open 间 CSS 过渡） */
  opacity: 0;
  visibility: hidden;
  pointer-events: none;
  transform: translateY(-6px) scaleY(0.96);
  transform-origin: top left;
  transition: opacity var(--ip-duration-fast) var(--ip-ease-out),
    transform var(--ip-duration-fast) var(--ip-ease-out),
    visibility var(--ip-duration-fast);
}
.switcher-menu.open {
  opacity: 1;
  visibility: visible;
  pointer-events: auto;
  transform: none;
}
/* 收起态变体：菜单改从胶囊右侧弹出（rail 模式无下方空间），定宽不随胶囊拉伸 */
.switcher-menu.collapsed {
  top: 0;
  left: calc(100% + var(--ip-spacing-2));
  right: auto;
  width: 240px;
}

/* ===== 收起态菜单头部：快速新建 / 项目列表两入口（展开态胶囊动作的菜单内形态）。
   sticky 吸附菜单顶（列表滚长时入口恒可达）；padding 左 16px 对齐列表项文字
   起点（list 容器 6px + 项内 10px）；bg 实底防列表从头部底下透出 */
.switcher-menu-header {
  position: sticky;
  top: 0;
  z-index: var(--ip-z-badge);
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--ip-spacing-2) var(--ip-spacing-4) var(--ip-spacing-1_5);
  background-color: var(--ip-color-bg-elevated);
  border-bottom: 1px solid var(--ip-color-border-default);
}

.menu-header-label {
  font-size: var(--ip-text-micro-size);
  color: var(--ip-color-text-tertiary);
}

.menu-header-actions {
  display: flex;
  gap: 2px;
}

.menu-action-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 28px;
  height: 28px;
  border: none;
  border-radius: var(--ip-radius-md);
  background: none;
  cursor: pointer;
  color: var(--ip-color-text-tertiary);
  transition: background-color var(--ip-duration-fast) var(--ip-ease-out),
    color var(--ip-duration-fast) var(--ip-ease-out);
}
.menu-action-btn:hover {
  background-color: var(--ip-color-bg-sidebar-item-hover);
  color: var(--ip-primary-600);
}

/* 菜单内迷你表单行：内部控件复用 .switcher-create 同款，外沿对齐列表容器 */
.menu-create-row {
  margin: var(--ip-spacing-1_5) var(--ip-spacing-1_5) 0;
}

.switcher-item {
  display: flex;
  align-items: center;
  gap: var(--ip-spacing-2);
  width: 100%;
  padding: 7px var(--ip-spacing-2_5);
  border-radius: var(--ip-radius-md);
  border: none;
  background: none;
  cursor: pointer;
  font-family: inherit;
  text-align: left;
  transition: background-color var(--ip-duration-fast) var(--ip-ease-out);
}
.switcher-item:hover { background-color: var(--ip-color-bg-sidebar-item-hover); }
.switcher-item.active { background-color: var(--ip-color-bg-sidebar-item-active); }

/* 前导标记列：固定 20px 宽（主色/灰圆点），让标记与文字左对齐 */
.item-mark {
  width: 20px;
  height: 20px;
  flex-shrink: 0;
  display: flex;
  align-items: center;
  justify-content: center;
}
.item-mark .item-dot {
  width: 8px;
  height: 8px;
}

.switcher-list {
  padding: var(--ip-spacing-1_5);
  display: flex;
  flex-direction: column;
  gap: 2px;
}

.item-name {
  flex: 1;
  min-width: 0;
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-primary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.switcher-item.active .item-name { font-weight: var(--ip-font-weight-medium); }

.item-check { flex-shrink: 0; color: var(--ip-primary-600); }

.switcher-sep {
  height: 1px;
  background-color: var(--ip-color-border-default);
  margin: 4px 2px;
}
</style>
