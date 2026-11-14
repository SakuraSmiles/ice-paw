<script setup lang="ts">
// DelegationCard.vue — 父会话里 delegate_to_agent 的委派卡片（MA-1，v1 最小要素）
//
// 取代该工具调用的通用工具行渲染：目标 agent / 状态 / 跳转子会话轨迹。
// 形态不锁设计（评审拍板：实现期用户看着效果边看边调），本轮只保骨架：
// - 进行中：任务摘要 + 像素格 StatusGlyph（主色，2026-09-04 语系统一）；
//   chat:delegation-started 推送后子会话创建即可达（运行中也可跳——childConvId
//   由 ChatMessages 取数层从 store 补齐）
// - 完成/失败：专家名 + 轮数 + finish_reason 徽章 + 「打开任务」入口
// 展开看原始参数/结果走原工具行（本卡片不重复承载，减少双份维护）。
import { computed } from "vue";
import { Network } from "@lucide/vue";
import { useAgentStore } from "../../stores/agent";
import { PROJECT_COLLABORATION_LABEL } from "../../utils/projectCollaboration";
import EntityAvatar from "../common/EntityAvatar.vue";
import StatusGlyph from "./StatusGlyph.vue";

const props = defineProps<{
  /** 卡变体（批 P1-5）：delegate=委派存量专家（默认）；worker=临时工作者
   *  （spawn_worker 复用本卡——标题与语义切换，状态/跳转体系共用）；
   *  async=异步委派（批 P2-1b——状态由子会话在途桶驱动，不随回执秒变完成） */
  cardKind?: "delegate" | "worker" | "async" | "router";
  /** 目标 agent 显示名（参数里的 agent_id 原样兜底；worker=引擎生成的工作者名） */
  agentName: string;
  /** 目标 agent id（可解析时用于头像；流式参数未到齐为 null → 走名字渐变兜底） */
  agentId?: string | null;
  /** 委派任务文本（参数 task，截断展示；worker 卡显示 purpose） */
  task: string;
  /** running=进行中（无结果）；done=正常回传；error=Err 回传 */
  status: "running" | "done" | "error" | "accepted";
  channelConvId?: string | null;
  taskRef?: string | null;
  note?: string | null;
  /** 子会话 id（完成后才有；运行中为 null → 跳转钮隐藏） */
  childConvId?: string | null;
  /** 专家跑了多少轮（done 时展示） */
  rounds?: number | null;
  /** 终止原因词表（stop/cancelled/budget_exceeded/…） */
  finishReason?: string | null;
}>();

const agent = useAgentStore();
/** 头像取数：agentId 命中 store 才有 image，否则纯名字兜底。 */
const targetAgent = computed(() => (props.agentId ? agent.getById(props.agentId) : undefined));

const emit = defineEmits<{
  (e: "open-child", childId: string): void;
  (e: "open-channel", target: { channelId: string; taskRef: string | null }): void;
}>();

function openChild() {
  if (props.childConvId) emit("open-child", props.childConvId);
}

const STATUS_TEXT: Record<string, string> = {
  running: "执行中",
  done: "已完成",
  error: "失败",
  accepted: `已提交${PROJECT_COLLABORATION_LABEL}`,
};

// 只替换已知的协议说明，未知 note 仍原样展示，避免漏掉权限或后续操作提示。
const LEGACY_ROUTER_RECEIPT_NOTES = new Set([
  "已交由项目 Router 调度",
  "协作任务已提交项目频道，由 Router 统一分派和推进。结果会回到本会话；请结束当前回合或继续其它工作，不要轮询等待。可在项目频道查看任务或停止本批协作。",
]);
const acceptedNote = computed(() => {
  const note = props.note?.trim();
  if (props.cardKind === "router" && (!note || LEGACY_ROUTER_RECEIPT_NOTES.has(note))) {
    return "结果会回到本会话，可在项目协作查看进展或停止任务。";
  }
  return note || "任务已提交，可查看分工、进展与结果";
});

const FINISH_LABEL: Record<string, string> = {
  stop: "正常完成",
  cancelled: "已取消",
  abort: "中止",
  budget_exceeded: "预算触顶",
  stuck: "疑似卡住",
};
</script>

<template>
  <div class="dlg-card" :data-status="status">
    <div class="dlg-head">
      <Network v-if="cardKind === 'router'" class="dlg-router-icon" :size="20" aria-hidden="true" />
      <EntityAvatar
        v-else
        class="dlg-avatar"
        :name="targetAgent?.name ?? agentName"
        :image="targetAgent?.avatar ?? null"
        size="sm"
      />
      <span class="dlg-title">
        {{ cardKind === "router" ? PROJECT_COLLABORATION_LABEL : cardKind === "worker" ? `临时工作者 ${agentName}`
           : cardKind === "async" ? `异步委派给 ${agentName}` : `委派给 ${agentName}` }}
      </span>
      <span class="dlg-status">
        <StatusGlyph :status="status === 'accepted' ? 'pending' : status" :label="status === 'accepted' ? STATUS_TEXT.accepted : undefined" />
        {{ cardKind === 'router' && status === 'running' ? '提交中…' : STATUS_TEXT[status] }}
      </span>
    </div>
    <div class="dlg-task" :title="task">{{ task }}</div>
    <div class="dlg-foot">
      <span v-if="status !== 'running'" class="dlg-meta">
        <!-- 回执原文保留在原始工具结果；卡片以固定功能名称提供当前导航。 -->
        <template v-if="status === 'accepted'">{{ acceptedNote }}</template>
        <template v-else-if="status === 'done'">
          <template v-if="cardKind === 'async'">任务已完成 · 汇报已回到对话</template>
          <template v-else>
            {{ finishReason === 'stop' ? FINISH_LABEL.stop : (finishReason ? `${FINISH_LABEL[finishReason] ?? finishReason}（${finishReason}）` : '') }}
            <template v-if="rounds != null"> · {{ rounds }} 轮</template>
          </template>
        </template>
        <template v-else>调用失败，详见展开的原始结果</template>
      </span>
      <button
        v-if="channelConvId"
        class="dlg-open"
        title="前往项目协作查看分工、进展与结果"
        @click.stop="emit('open-channel', { channelId: channelConvId, taskRef: taskRef ?? null })"
      >查看协作进展</button>
      <button
        v-else-if="childConvId"
        class="dlg-open"
        title="打开任务详情（子会话，默认轨迹视图）"
        @click.stop="openChild"
      >
        打开任务
      </button>
    </div>
  </div>
</template>

<style scoped>
/* 委派卡片与工具行同族视觉（tools-strip 语境），但作为「会话级事件」用左侧
   竖线强调边；底色遵循 tint 令牌约定（soft-bg），不直接用 primary-50/100。 */
.dlg-card {
  border: 1px solid var(--ip-color-border-default);
  border-left: 3px solid var(--ip-primary-400);
  border-radius: var(--ip-radius-md);
  background: var(--ip-primary-soft-bg, var(--ip-color-bg-secondary));
  padding: var(--ip-spacing-2) var(--ip-spacing-3);
  display: flex;
  flex-direction: column;
  /* 5px 无等值令牌，就近映射 1_5=6px（与 .dlg-head 行距同值，节奏一致） */
  gap: var(--ip-spacing-1_5);
  max-width: 560px;
}
.dlg-card[data-status="error"] { border-left-color: var(--ip-danger-base); }
.dlg-card[data-status="running"] { border-left-color: var(--ip-primary-400); }

.dlg-head { display: flex; align-items: center; gap: var(--ip-spacing-1_5); }
/* 目标 agent 头像（sm=20px，EntityAvatar 三级链；取代旧交换箭头图标） */
.dlg-avatar { flex-shrink: 0; }
.dlg-router-icon { flex-shrink: 0; color: var(--ip-primary-600); }
.dlg-title { font-size: var(--ip-text-body-sm-size); font-weight: var(--ip-font-weight-semibold); color: var(--ip-color-text-primary); }
.dlg-status { margin-left: auto; display: flex; align-items: center; gap: 5px; font-size: var(--ip-text-caption-size); color: var(--ip-color-text-tertiary); }
/* 状态指示已换 StatusGlyph（像素格/环形对勾/环形叉）；running 左边线随语系统一主色 */

.dlg-task {
  font-size: var(--ip-text-caption-size);
  color: var(--ip-color-text-secondary);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.dlg-foot { display: flex; align-items: center; gap: var(--ip-spacing-2); min-height: 22px; }
.dlg-meta { font-size: var(--ip-text-caption-size); color: var(--ip-color-text-tertiary); }
.dlg-open {
  margin-left: auto;
  border: none;
  background: none;
  color: var(--ip-primary-600);
  font-size: var(--ip-text-caption-size);
  cursor: pointer;
  padding: 2px var(--ip-spacing-1_5);
  border-radius: var(--ip-radius-sm);
}
.dlg-open:hover { background: var(--ip-primary-soft-bg, rgba(0, 0, 0, 0.05)); }
</style>
