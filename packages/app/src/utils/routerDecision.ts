import type { RouterDecisionPayload, RouterModelCallPayload } from "../types";

/** Router 请求的轮头投影；独立于模型回合 turn_ended，不带虚构轮数或用量。 */
export interface RouterTurnStatus {
  state: "running" | "completed" | "blocked" | "cancelled" | "failed" | "gated" | "redirected";
  label: string;
  terminal: boolean;
  decision: RouterDecisionPayload;
}

export function nextRouterTurnStatus(previous: RouterTurnStatus | null, p: RouterDecisionPayload): RouterTurnStatus {
  let state: RouterTurnStatus["state"] = "running";
  let label = "进行中";
  if (p.action === "workflow") {
    if (p.phase === "completed") { state = "completed"; label = "协作已结束，待验收"; }
    else if (p.phase === "blocked") { state = "blocked"; label = "等待处理"; }
    else if (p.phase === "cancelled") { state = "cancelled"; label = "已停止"; }
  } else if (p.trigger.kind !== "review") {
    if (p.phase === "completed" && p.action === "gate") { state = "gated"; label = "未派发任务"; }
    else if (p.phase === "completed" && p.action === "redirect") { state = "redirected"; label = "等待补充信息"; }
    // 部分派发失败仍可能有子任务运行；没有真实目标的初始失败才是终态。
    // 初始取消当前也记 failed，仅展示其真实原因，不从文案猜成 cancelled。
    else if (p.phase === "failed" && p.targets.length === 0) { state = "failed"; label = "调度未完成"; }
  }
  const next = { state, label, terminal: state !== "running", decision: p };
  // 引擎终态权威高于模型复核；迟到 review 或单次派发错误不能重新打开/改写已收口请求。
  if (previous?.terminal && (previous.decision.action === "workflow" && p.action !== "workflow" || !next.terminal)) return previous;
  return next;
}

/** 聊天通知与轨迹共用阶段词表；未派发时绝不承诺已经开始执行。 */
export function routerDecisionLabel(p: RouterDecisionPayload): string {
  if (p.action === "workflow") return p.phase === "cancelled" ? "Router 协作流程已停止"
    : p.phase === "blocked" ? "Router 协作流程等待处理" : "Router 协作流程已结束";
  if (p.phase === "failed" || p.action === "error") return "Router 调度未完成";
  if (p.action === "complete") return "Router 阶段工作已完成，等待验收";
  if (p.action === "blocked") return "Router 需要你补充或处理后继续";
  if (p.action === "continue") {
    if (p.trigger.kind === "followup") return p.phase === "planned"
      ? "Router 按引用继续原任务，等待启动" : "Router 原任务已继续";
    return p.phase === "planned" ? "Router 已规划继续处理原任务" : "Router 继续处理原任务";
  }
  if (p.phase === "planned") return p.action === "spawn" ? "Router 已规划创建任务" : "Router 已规划分派";
  if (p.phase === "dispatched") return `Router 已派发 ${p.targets.length} 个任务`;
  if (p.action === "gate") return "Router 未派发任务";
  if (p.action === "redirect") return "Router 需要补充信息，尚未分派";
  return "Router 调度已结束";
}

export function routerDecisionSummary(p: RouterDecisionPayload): string {
  const label = routerDecisionLabel(p);
  if (p.reason?.startsWith(`${label}：`)) return p.reason;
  return p.reason ? `${label}：${p.reason}` : label;
}

export function routerModelCallSummary(p: RouterModelCallPayload): string {
  const state = p.phase === "started" ? "开始" : p.status === "failed" ? "失败"
    : p.status === "cancelled" ? "已停止" : "结束";
  return `Router 模型调用${state} · ${p.model}`;
}
