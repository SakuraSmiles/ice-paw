<script setup lang="ts">
// 浏览器原生 modal 负责 Tab 范围与背景不可交互；业务只接关闭与初始焦点。
// https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/dialog
import { onBeforeUnmount, onDeactivated, onMounted, ref } from "vue";
import { useEscapeStack } from "../../composables/useEscapeStack";

const props = withDefaults(defineProps<{
  label: string;
  dismissible?: boolean;
  initialFocus?: string;
}>(), { dismissible: true, initialFocus: "[autofocus], button:not(:disabled)" });
const emit = defineEmits<{ close: [] }>();
const dialog = ref<HTMLDialogElement | null>(null);
let opener: HTMLElement | null = null;

function requestClose() {
  if (props.dismissible) emit("close");
}

useEscapeStack(requestClose, () => !!dialog.value?.open);

onMounted(() => {
  opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
  const element = dialog.value;
  if (!element) return;
  element.showModal();
  // 明确业务首焦点：选择器优先候选项，危险操作优先取消，不默认聚焦确认删除。
  const target = element.querySelector<HTMLElement>(props.initialFocus);
  target?.focus({ preventScroll: true });
});

function closeDialog() {
  const element = dialog.value;
  const ownedFocus = !!element?.contains(document.activeElement);
  element?.close();
  // 原生关闭已恢复焦点时不重复移动；触发控件被移除或焦点已转走时也不抢焦点。
  if (ownedFocus && opener?.isConnected
    && (document.activeElement === document.body || element?.contains(document.activeElement))) {
    opener.focus({ preventScroll: true });
  }
}

onBeforeUnmount(closeDialog);
onDeactivated(() => { closeDialog(); emit("close"); });
</script>

<template>
  <dialog
    ref="dialog"
    class="modal-overlay"
    :aria-label="label"
    aria-modal="true"
    @cancel.prevent="requestClose"
    @click.self="requestClose"
  ><slot /></dialog>
</template>

<style scoped>
.modal-overlay {
  position: fixed;
  inset: 0;
  width: 100%;
  height: 100%;
  max-width: none;
  max-height: none;
  margin: 0;
  padding: 0;
  border: none;
  color: inherit;
}
.modal-overlay:not([open]) { display: none; }
.modal-overlay::backdrop { background: transparent; }
</style>
