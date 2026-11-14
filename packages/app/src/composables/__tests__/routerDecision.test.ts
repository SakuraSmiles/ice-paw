import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { listen } from "@tauri-apps/api/event";
import { flushPromises } from "@vue/test-utils";
import { bridge } from "../../api/bridge";
import { useChatStore } from "../../stores/chat";
import { initChannel, loadChannelNotices, useChannel } from "../useChannel";
import { buildRows, countByFilterKey, type EventRow } from "../useTrajectory";
import { routerDecisionSummary } from "../../utils/routerDecision";
import type { RouterDecisionPayload, SessionEvent } from "../../types";

function event(seq: number, phase: RouterDecisionPayload["phase"], id = "decision1"): SessionEvent {
  return { id: seq, seq, session_id: "channel", actor: "agent:router", turn_id: "user-message",
    message_id: null, created_at: `2026-11-14T12:00:0${seq}Z`, kind: "router_decision", payload: {
      v: 1, decision_id: id, phase, action: "assign", trigger: { kind: "message", reference_id: "user-message" },
      source_conversation_id: "channel", router_agent_id: "router", router_conversation_id: "router-session",
      candidates: [{ agent_id: "writer", name: "写手" }], targets: phase === "planned" ? [] : [{ agent_id: "writer", child_conversation_id: "child" }],
      reason: "按能力分派", usage: null,
    } };
}
let cleanup: (() => void) | undefined;
beforeEach(() => {
  setActivePinia(createPinia());
  useChatStore().conversations = [{ id: "channel", agent_id: "router", title: "频道", kind: "channel",
    pinned: false, created_at: "2026-11-14 12:00:00", updated_at: "2026-11-14 12:00:00" }];
});
afterEach(() => { cleanup?.(); cleanup = undefined; vi.restoreAllMocks(); });

describe("Router decision consumption", () => {
  it("does not let a late planned snapshot replace a newer dispatch", async () => {
    let resolve!: (events: SessionEvent[]) => void;
    const oldRead = new Promise<SessionEvent[]>((done) => { resolve = done; });
    vi.spyOn(bridge.trajectory, "listEvents").mockReturnValueOnce(oldRead).mockResolvedValueOnce([event(2, "dispatched")]);
    const first = loadChannelNotices("channel");
    await loadChannelNotices("channel");
    resolve([event(1, "planned")]);
    await first;
    expect(useChannel().notices.value.map((e) => e.seq)).toEqual([2]);
  });
  it("keeps the latest phase per decision in chat, and consumes appended Router events", async () => {
    const planned = event(1, "planned");
    const dispatched = event(2, "dispatched");
    const completed = event(3, "completed");
    const another = event(4, "planned", "decision2");
    const list = vi.spyOn(bridge.trajectory, "listEvents").mockResolvedValue([planned, dispatched, completed, another]);
    await loadChannelNotices("channel");
    expect(useChannel().notices.value.map((e) => e.seq)).toEqual([3, 4]);
    let onEvent: (e: { payload: { conversation_id: string; kind: string } }) => void = () => {};
    vi.mocked(listen).mockImplementation(async (_name, handler) => { onEvent = handler as typeof onEvent; return () => {}; });
    cleanup = await initChannel();
    list.mockResolvedValue([planned, dispatched, completed, another, event(5, "failed", "decision2")]);
    onEvent({ payload: { conversation_id: "channel", kind: "router_decision" } });
    await flushPromises();
    expect(useChannel().notices.value.map((e) => e.seq)).toEqual([3, 5]);
    await loadChannelNotices(null);
    expect(useChannel().notices.value).toEqual([]);
  });

  it("keeps all phases in the real triggering turn and channel filter; failed is an error", () => {
    const events = [event(1, "planned"), event(2, "dispatched"), event(3, "failed")];
    const options = { collapsedTurns: new Set<string>(), hiddenKinds: new Set<"channel">(), query: "", turnOffset: 0 };
    const rows = buildRows(events, options);
    const entries = rows.filter((r): r is EventRow => r.type === "event");
    expect(entries.map((r) => r.event.seq)).toEqual([1, 2, 3]);
    expect(entries.map((r) => r.turnKey)).toEqual(["user-message", "user-message", "user-message"]);
    expect(entries.map((r) => r.isError)).toEqual([false, false, true]);
    expect(entries[0].summary).toContain("已规划分派");
    expect(entries[1].summary).toContain("已派发 1 个任务");
    expect(countByFilterKey(events)).toEqual({ channel: 3 });
    expect(buildRows(events, { ...options, hiddenKinds: new Set(["channel"]) }).filter((r) => r.type === "event")).toEqual([]);
  });

  it("gate and redirect state that nothing was dispatched, without inventing a destination", () => {
    const base = event(1, "completed");
    if (base.kind !== "router_decision") throw new Error("fixture kind");
    expect(routerDecisionSummary({ ...base.payload, action: "gate", targets: [] })).toBe("Router 未派发任务：按能力分派");
    expect(routerDecisionSummary({ ...base.payload, action: "redirect", reason: "请补充输出格式", targets: [] }))
      .toBe("Router 需要补充信息，尚未分派：请补充输出格式");
    expect(routerDecisionSummary({ ...base.payload, action: "complete", reason: "产物已回报" }))
      .toBe("Router 阶段工作已完成，等待验收：产物已回报");
    expect(routerDecisionSummary({ ...base.payload, action: "blocked", reason: "需要访问权限" }))
      .toBe("Router 需要你补充或处理后继续：需要访问权限");
    expect(routerDecisionSummary({ ...base.payload, action: "continue", phase: "planned", reason: "补齐原任务" }))
      .toBe("Router 已规划继续处理原任务：补齐原任务");
    expect(routerDecisionSummary({ ...base.payload, action: "continue", phase: "dispatched", reason: "补齐原任务" }))
      .toBe("Router 继续处理原任务：补齐原任务");
    expect(routerDecisionSummary({ ...base.payload, action: "workflow", phase: "cancelled", reason: "你已停止本批任务" }))
      .toBe("Router 协作流程已停止：你已停止本批任务");
    expect(routerDecisionSummary({ ...base.payload, action: "workflow", phase: "blocked", reason: "需要更多信息" }))
      .toBe("Router 协作流程等待处理：需要更多信息");
    const followup = { ...base.payload, action: "continue" as const,
      trigger: { kind: "followup" as const, reference_id: "new-user-message" }, reason: "按引用补充原任务" };
    expect(routerDecisionSummary({ ...followup, phase: "planned" }))
      .toBe("Router 按引用继续原任务，等待启动：按引用补充原任务");
    expect(routerDecisionSummary({ ...followup, phase: "dispatched" }))
      .toBe("Router 原任务已继续：按引用补充原任务");
  });

  it("shows a complete engine error once without changing the stored reason", () => {
    const base = event(1, "failed");
    if (base.kind !== "router_decision") throw new Error("fixture kind");
    const reason = "Router 调度未完成：需要授权的任务尚未获得执行许可，因此没有启动。请重试并处理授权提示。";
    const payload = { ...base.payload, reason };
    expect(routerDecisionSummary(payload)).toBe(reason);
    expect(payload.reason).toBe(reason);
  });

  it("keeps source attachment authorization in trajectory only, with no claim it was read", async () => {
    const access: SessionEvent = { id: 1, seq: 1, session_id: "child", actor: "agent:router", turn_id: "initial",
      message_id: null, created_at: "2026-11-14 12:00:00", kind: "router_attachment_access",
      payload: { v: 1, parent_conversation_id: "channel", source_message_ids: ["m1", "m2"], initial_message_id: "initial" } };
    const rows = buildRows([access], { collapsedTurns: new Set(), hiddenKinds: new Set(), query: "", turnOffset: 0 });
    const entry = rows.find((r): r is EventRow => r.type === "event");
    expect(entry?.summary).toBe("获准读取 2 条来源消息的附件");
    expect(entry?.turnKey).toBe("initial");
    expect(countByFilterKey([access])).toEqual({ channel: 1 });
    vi.spyOn(bridge.trajectory, "listEvents").mockResolvedValue([access]);
    await loadChannelNotices("channel");
    expect(useChannel().notices.value).toEqual([]);
  });
});
