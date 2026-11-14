<!--
  ChannelNotice — 频道行为事件通知条（选举/统筹位/点名路由，内联消息流）

  渲染 channel_election / channel_coordinator / channel_mention 三 kind 的
  SessionEvent（useChannel 提供，按 created_at 与消息组交错）。事件是行为
  事实非消息——不占气泡位，居中细行呈现（date-divider 的信息加强版）。

  agent 名解析：优先 payload 内名字（from_agent_id 只有 id，走 agent store
  兜底「已退出成员」）——提及自身无名字快照的字段只补 id 语义，用 store
  名字解析 + 诚实回退。

  Props: event（三 kind 之一）
-->
<script setup lang="ts">
import { computed } from "vue";
import { AtSign, Shield, Vote, Network } from "@lucide/vue";
import { useAgentStore } from "../../stores/agent";
import { useChatStore } from "../../stores/chat";
import { timeAgo } from "../../utils/time";
import { routerDecisionSummary } from "../../utils/routerDecision";
import type { SessionEvent } from "../../types";

const props = defineProps<{ event: SessionEvent }>();
const agent = useAgentStore();
const chat = useChatStore();
const decision = computed(() => props.event.kind === "router_decision" ? props.event.payload : null);
const targets = computed(() => decision.value?.phase === "planned" ? [] : decision.value?.targets ?? []);
function targetName(agentId: string): string {
  return decision.value?.candidates.find((c) => c.agent_id === agentId)?.name
    ?? agent.getById(agentId)?.name ?? "任务";
}

/** 护栏拦截原因词表（与后端 blocked_reason 六值镜像；机理长文不进通知条） */
const BLOCKED_LABELS: Record<string, string> = {
  pair_repeat: "乒乓互 @ 拦截",
  chain_limit: "接力链达上限",
  frequency: "频率闸拦截",
  user_preempted: "用户插话，接力取消",
  ambiguous_name: "成员重名，点名歧义",
  coordinator_failed: "统筹者故障，降级处理",
};

const kind = computed(() => props.event.kind);
const migration = computed(() => kind.value === "channel_router_migrated");
const legacyRecord = computed(() => kind.value === "channel_election" || kind.value === "channel_coordinator"
  || (props.event.kind === "channel_mention" && (props.event.payload.broadcast === true
    || props.event.payload.blocked_reason === "coordinator_failed")));

/** agent 名解析（频道成员可能已删——store 查无回退「已退出成员」） */
function nameOf(agentId: string | null | undefined): string {
  if (!agentId) return "";
  return agent.getById(agentId)?.name ?? "已退出成员";
}

/** 通知主体文案（按 kind 分派；文案克制、无感叹） */
const text = computed<string>(() => {
  if (migration.value) return "已启用项目协作。历史消息保留，之前未完成的任务可引用后重新发送继续。";
  if (decision.value) return routerDecisionSummary(decision.value);
  if (kind.value === "channel_mention") {
    const p = props.event.payload as import("../../types").ChannelMentionPayload;
    if (p.blocked_reason) {
      const label = BLOCKED_LABELS[p.blocked_reason] ?? p.blocked_reason;
      const from = p.from_agent_id
        ? `${nameOf(p.from_agent_id)} @ ${nameOf(p.to_agent_id)}`
        : p.broadcast ? `广播 · ${nameOf(p.to_agent_id)}` : `点名 ${nameOf(p.to_agent_id)}`;
      return `${from}：${label}`;
    }
    // from=null 派发的兜底分词：广播接令已被 useChannel 过滤；真 @ 点名的常规
    // 路径是吸入被点名成员气泡（ChatMessages 图标标注）——落到此处居中条 =
    // 组不在加载窗口等兜底场景。分词按发起者拆分：首跳点名不带「接力」。
    if (!p.from_agent_id && p.broadcast) return `广播 · ${nameOf(p.to_agent_id)} 接令`;
    if (!p.from_agent_id) return `用户 点名 ${nameOf(p.to_agent_id)}`;
    return `${nameOf(p.from_agent_id)} 点名 ${nameOf(p.to_agent_id)} 接力`;
  }
  if (kind.value === "channel_election") {
    const p = props.event.payload as import("../../types").ChannelElectionPayload;
    if (p.phase === "started") return "发起了统筹者自选举";
    if (p.phase === "vote") {
      const voter = nameOf(p.vote?.voter_agent_id);
      if (!p.vote?.candidate_agent_id) return `${voter} 弃权`;
      return `${voter} 投给 ${nameOf(p.vote.candidate_agent_id)}`;
    }
    const winner = p.result?.winner_agent_id ? nameOf(p.result.winner_agent_id) : null;
    return winner ? `${winner} 当选统筹者` : "全员弃权，统筹位空缺";
  }
  // channel_coordinator
  const p = props.event.payload as import("../../types").ChannelCoordinatorPayload;
  const who = p.agent_id ? nameOf(p.agent_id) : "";
  switch (p.action) {
    case "appointed": return `${who} 被指定为统筹者`;
    case "removed": return `${who} 的统筹位已罢免`;
    case "failed-over": return `统筹者故障，换帅至 ${who || "空缺"}`;
    default: return `${who} 当选统筹者`; // elected
  }
});

const icon = computed(() => {
  if (decision.value || migration.value) return Network;
  if (kind.value === "channel_mention") return AtSign;
  if (kind.value === "channel_election") return Vote;
  return Shield;
});

/** 拦截/降级态走中性灰；当选/指定走主色（Crown 只做 icon 变体不引入新色） */
const tone = computed(() => {
  if (migration.value) return "info";
  if (decision.value) return decision.value.phase === "failed" ? "danger"
    : decision.value.phase === "cancelled" ? "muted" : "info";
  if (kind.value === "channel_mention") {
    const p = props.event.payload as import("../../types").ChannelMentionPayload;
    return p.blocked_reason ? "muted" : "info";
  }
  if (kind.value === "channel_election") {
    const p = props.event.payload as import("../../types").ChannelElectionPayload;
    return p.phase === "result" && p.result?.winner_agent_id ? "info" : "muted";
  }
  const p = props.event.payload as import("../../types").ChannelCoordinatorPayload;
  return p.action === "appointed" || p.action === "elected" ? "info" : "muted";
});

const timeLabel = computed(() => timeAgo(props.event.created_at));
</script>

<template>
  <div :class="['channel-notice', tone, { 'router-notice': decision || migration }]" :title="text">
    <component :is="icon" :size="12" aria-hidden="true" />
    <span v-if="legacyRecord" class="channel-notice-history">旧版历史</span>
    <span class="channel-notice-text">{{ text }}</span>
    <button
      v-for="target in targets"
      :key="target.child_conversation_id"
      class="router-target"
      type="button"
      :aria-label="`查看 ${targetName(target.agent_id)} 的任务`"
      @click="chat.openConversationAtTrajectory(target.child_conversation_id)"
    >查看 {{ targetName(target.agent_id) }} 的任务</button>
    <button
      v-if="decision?.router_conversation_id"
      class="router-trace"
      type="button"
      @click="chat.openConversationAtTrajectory(decision.router_conversation_id)"
    >查看调度轨迹</button>
    <span class="channel-notice-time" :title="event.created_at">{{ timeLabel }}</span>
  </div>
</template>

<style scoped>
/* 居中细行通知条（不占气泡位；与 date-divider 同一呈现家族但带图标与时间） */
.channel-notice {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: var(--ip-spacing-1_5);
  max-width: 100%;
  padding: 2px var(--ip-spacing-2);
  margin: var(--ip-spacing-1) auto;
}
.channel-notice svg { display: inline-block; flex-shrink: 0; }
.channel-notice.info svg { color: var(--ip-primary-600); }
.channel-notice.muted svg { color: var(--ip-color-text-tertiary); }
.channel-notice-text {
  font-size: var(--ip-text-micro-size);
  color: var(--ip-color-text-secondary);
  overflow: hidden; white-space: nowrap; text-overflow: ellipsis;
}
.channel-notice.info .channel-notice-text { color: var(--ip-primary-600); }
.channel-notice.danger .channel-notice-text,
.channel-notice.danger svg { color: var(--ip-danger-text); }
.router-notice { flex-wrap: wrap; justify-content: flex-start; }
.router-notice .channel-notice-text { white-space: normal; overflow-wrap: anywhere; }
.router-target, .router-trace {
  border: 1px solid var(--ip-color-border-default);
  border-radius: var(--ip-radius-sm);
  background: var(--ip-color-bg-primary);
  color: var(--ip-primary-600);
  padding: var(--ip-spacing-1) var(--ip-spacing-2);
  font-size: var(--ip-text-micro-size);
  cursor: pointer;
}
.router-target:hover, .router-trace:hover { background: var(--ip-primary-50); }
.channel-notice-history, .channel-notice-time {
  flex-shrink: 0;
  font-size: var(--ip-text-micro-size);
  color: var(--ip-color-text-tertiary);
}
</style>
