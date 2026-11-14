<script setup lang="ts">
// MoreMenu.vue — 更多操作下拉菜单（⋮ kebab）
// 通用下拉：点 ⋙ 展开菜单项，点外部收起。
// item 带 confirmText 时，点击不立即触发，而是就地切换为「确认/取消」二次确认态。
import { ref, nextTick, useId } from "vue";
import { Check, MoreVertical, X } from "@lucide/vue";
import { useClickOutside } from "../../composables/useClickOutside";
import { useEscapeStack } from "../../composables/useEscapeStack";

defineProps<{
  items: { label: string; value: string; danger?: boolean; confirmText?: string }[];
}>();

const emit = defineEmits<{ select: [value: string] }>();

const open = ref(false);
const confirming = ref<string | null>(null);
const wrapRef = ref<HTMLElement | null>(null);
const triggerRef = ref<HTMLButtonElement | null>(null);
const menuRef = ref<HTMLElement | null>(null);
const menuId = useId();

function close(returnFocus = false) {
  open.value = false;
  confirming.value = null;
  if (returnFocus) triggerRef.value?.focus();
}
async function show(edge: "first" | "last" = "first") {
  open.value = true;
  await nextTick();
  if (!open.value) return;
  const buttons = menuRef.value?.querySelectorAll<HTMLButtonElement>("button");
  buttons?.[edge === "last" ? buttons.length - 1 : 0]?.focus();
}
function onTriggerKeydown(event: KeyboardEvent) {
  if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
  event.preventDefault();
  void show(event.key === "ArrowUp" ? "last" : "first");
}
function onMenuKeydown(event: KeyboardEvent) {
  if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
  const buttons = [...(menuRef.value?.querySelectorAll<HTMLButtonElement>("button") ?? [])];
  if (!buttons.length) return;
  event.preventDefault();
  const index = buttons.indexOf(document.activeElement as HTMLButtonElement);
  const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1
    : (index + (event.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
  buttons[next].focus();
}
function onFocusout(event: FocusEvent) {
  if (event.relatedTarget) {
    if (!wrapRef.value?.contains(event.relatedTarget as Node)) close();
    return;
  }
  void nextTick(() => { if (!wrapRef.value?.contains(document.activeElement)) close(); });
}

function toggle() {
  if (open.value) close();
  else void show();
}

function onItemClick(item: { value: string; confirmText?: string }) {
  if (item.confirmText) {
    confirming.value = item.value; // 进入二次确认态
    void nextTick(() => menuRef.value?.querySelector<HTMLButtonElement>(".confirm-yes")?.focus());
  } else {
    close(true);
    emit("select", item.value);
  }
}
function doConfirm(value: string) {
  close(true);
  emit("select", value);
}
function cancelConfirm() {
  const value = confirming.value;
  confirming.value = null;
  void nextTick(() => {
    [...(menuRef.value?.querySelectorAll<HTMLButtonElement>(".more-item") ?? [])]
      .find((button) => button.dataset.value === value)?.focus();
  });
}
function onConfirmFocusout(event: FocusEvent) {
  const row = event.currentTarget as HTMLElement;
  if (event.relatedTarget) {
    if (!row.contains(event.relatedTarget as Node)) confirming.value = null;
    return;
  }
  const value = confirming.value;
  void nextTick(() => {
    if (confirming.value === value && !row.contains(document.activeElement)) confirming.value = null;
  });
}
useEscapeStack(() => { if (confirming.value) cancelConfirm(); else close(true); }, () => open.value);

// 外点收起并复位二次确认态。capture 阶段监听：MoreMenu 常处在带 @click.stop 的
// 容器（如 expand-panel）内，冒泡阶段会被 stop 拦截导致收不到外部点击；capture
// 在 stop 之前触发，能正常收起。只在展开期间监听。
useClickOutside(
  wrapRef,
  () => close(),
  () => open.value,
  { capture: true },
);
</script>

<template>
  <div ref="wrapRef" class="more-wrap" @focusout="onFocusout">
    <button ref="triggerRef" type="button" class="more-btn" :class="{ active: open }" title="更多操作" aria-label="更多操作" aria-haspopup="menu" :aria-expanded="open" :aria-controls="menuId" @click="toggle" @keydown="onTriggerKeydown">
      <MoreVertical :size="16" />
    </button>
    <Transition name="more-drop">
      <div v-if="open" :id="menuId" ref="menuRef" class="more-menu" role="menu" aria-label="更多操作" @click.stop @keydown="onMenuKeydown">
        <template v-for="item in items" :key="item.value">
          <!-- 二次确认态 -->
          <div v-if="confirming === item.value" class="confirm-row" @focusout="onConfirmFocusout">
            <span class="confirm-text">{{ item.confirmText }}</span>
            <div class="confirm-actions">
              <button type="button" role="menuitem" class="confirm-yes" title="确认删除" aria-label="确认删除" @click="doConfirm(item.value)">
                <Check :size="14" />
              </button>
              <button type="button" role="menuitem" class="confirm-no" title="取消" aria-label="取消" @click="cancelConfirm">
                <X :size="14" />
              </button>
            </div>
          </div>
          <!-- 普通项 -->
          <button
            v-else
            type="button"
            role="menuitem"
            :data-value="item.value"
            :class="['more-item', { danger: item.danger }]"
            @click="onItemClick(item)"
          >
            {{ item.label }}
          </button>
        </template>
      </div>
    </Transition>
  </div>
</template>

<style scoped>
.more-wrap {
  position: relative;
}

.more-btn {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 28px;
  height: 28px;
  flex-shrink: 0;
  color: var(--ip-color-text-tertiary);
  background: none;
  border: none;
  border-radius: var(--ip-radius-md);
  cursor: pointer;
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.more-btn:hover,
.more-btn.active {
  color: var(--ip-color-text-primary);
  background-color: var(--ip-color-bg-tertiary);
}

.more-menu {
  position: absolute;
  top: calc(100% + 4px);
  right: 0;
  z-index: var(--ip-z-dropdown);
  min-width: 148px;
  padding: 4px;
  background-color: var(--ip-color-bg-elevated);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-md);
  box-shadow: var(--ip-shadow-lg);
}

.more-item {
  display: block;
  width: 100%;
  padding: 7px var(--ip-spacing-2_5);
  text-align: left;
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-primary);
  background: none;
  border: none;
  border-radius: var(--ip-radius-sm);
  cursor: pointer;
  transition: background-color var(--ip-duration-fast) var(--ip-ease-out);
}
.more-item:hover {
  background-color: var(--ip-color-bg-tertiary);
}
.more-item.danger {
  color: var(--ip-danger-base);
}
.more-item.danger:hover {
  background-color: var(--ip-color-bg-tertiary);
  color: var(--ip-color-text-primary);
}

/* 二次确认态（就地，对齐 ChatHeader 会话删除的样式） */
.confirm-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: var(--ip-spacing-2) var(--ip-spacing-3);
  gap: var(--ip-spacing-2);
}
.confirm-text {
  font-size: var(--ip-text-body-sm-size);
  color: var(--ip-color-text-secondary);
  white-space: nowrap;
}
.confirm-actions {
  display: flex;
  gap: 4px;
}
.confirm-yes,
.confirm-no {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 28px;
  height: 28px;
  border: none;
  border-radius: var(--ip-radius-md);
  cursor: pointer;
  background: transparent;
  color: var(--ip-color-text-tertiary);
  transition: all var(--ip-duration-fast) var(--ip-ease-out);
}
.confirm-yes:hover {
  background-color: var(--ip-color-bg-tertiary);
  color: var(--ip-color-text-primary);
}
.confirm-no:hover {
  background-color: var(--ip-color-bg-tertiary);
  color: var(--ip-color-text-primary);
}

/* 下拉动画 */
.more-drop-enter-active {
  animation: more-in 0.12s ease-out;
}
.more-drop-leave-active {
  animation: more-in 0.1s ease-in reverse;
}
@keyframes more-in {
  from { opacity: 0; transform: translateY(-4px) scale(0.96); }
  to { opacity: 1; transform: translateY(0) scale(1); }
}
</style>
