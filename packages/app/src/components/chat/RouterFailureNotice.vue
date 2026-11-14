<script setup lang="ts">
import { computed } from "vue";
import { useRouter } from "vue-router";
import { AlertTriangle, X } from "@lucide/vue";
import { useChatStore } from "../../stores/chat";
import { useProjectStore } from "../../stores/project";
import { PROJECT_COLLABORATION_LABEL, projectCollaborationTitle } from "../../utils/projectCollaboration";
import { useRouterFailureNotice } from "../../composables/useRouterFailureNotice";

const chat = useChatStore();
const router = useRouter();
const { notice, dismiss } = useRouterFailureNotice();
const project = useProjectStore();
const title = computed(() => {
  const conv = chat.conversations.find((c) => c.id === notice.value?.conversation_id);
  return conv ? projectCollaborationTitle(conv, conv.project_id ? project.getById(conv.project_id)?.name : null) : PROJECT_COLLABORATION_LABEL;
});

function openChannel() {
  const id = notice.value?.conversation_id;
  if (!id) return;
  dismiss();
  chat.openTrajectoryNext = false;
  chat.selectConversation(id);
  void router.push({ name: "Home" });
}
</script>

<template>
  <aside v-if="notice" class="router-failure-notice" role="status" aria-live="polite">
    <AlertTriangle :size="18" class="failure-icon" aria-hidden="true" />
    <div class="failure-content">
      <strong>{{ title }} · 任务未完成</strong>
      <p>{{ notice.message }}</p>
      <button type="button" class="failure-open" @click="openChannel">查看协作进展</button>
    </div>
    <button type="button" class="failure-dismiss" aria-label="关闭协作提示" @click="dismiss">
      <X :size="16" aria-hidden="true" />
    </button>
  </aside>
</template>

<style scoped>
.router-failure-notice {
  position: fixed;
  top: var(--ip-spacing-12);
  right: var(--ip-spacing-4);
  z-index: var(--ip-z-toast);
  display: flex;
  align-items: flex-start;
  gap: var(--ip-spacing-2);
  width: min(420px, calc(100vw - var(--ip-spacing-8)));
  padding: var(--ip-spacing-3);
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-lg);
  background: var(--ip-color-bg-elevated);
  box-shadow: var(--ip-shadow-lg);
  color: var(--ip-color-text-primary);
  font-size: var(--ip-text-body-sm-size);
}
.failure-icon { flex-shrink: 0; color: var(--ip-warning-text); }
.failure-content { flex: 1; min-width: 0; }
.failure-content strong { font-weight: var(--ip-font-weight-semibold); }
.failure-content p { margin: var(--ip-spacing-1) 0 var(--ip-spacing-2); color: var(--ip-color-text-secondary); overflow-wrap: anywhere; }
.failure-open { border: 0; background: transparent; color: var(--ip-primary-600); padding: var(--ip-spacing-1) 0; cursor: pointer; font-size: inherit; }
.failure-dismiss { display: flex; border: 0; background: transparent; color: var(--ip-color-text-tertiary); padding: var(--ip-spacing-1); border-radius: var(--ip-radius-sm); cursor: pointer; }
.failure-dismiss:hover { background: var(--ip-color-bg-secondary); }
</style>
