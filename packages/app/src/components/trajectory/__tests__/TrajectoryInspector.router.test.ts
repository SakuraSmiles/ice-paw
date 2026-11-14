import { describe, expect, it } from "vitest";
import { mount } from "@vue/test-utils";
import TrajectoryInspector from "../TrajectoryInspector.vue";
import { buildRows, type EventRow } from "../../../composables/useTrajectory";
import type { SessionEvent } from "../../../types";

function row(event: SessionEvent): EventRow {
  const result = buildRows([event], { collapsedTurns: new Set(), hiddenKinds: new Set(), query: "", turnOffset: 0 })
    .find((r): r is EventRow => r.type === "event");
  if (!result) throw new Error("missing event row");
  return result;
}
const base = { id: 1, seq: 1, session_id: "channel", actor: "agent:router", turn_id: "trigger", message_id: null, created_at: "2026-11-14 12:00:00" };

describe("Router audit inspector", () => {
  it("links the project/channel decision to both its system audit and source session", async () => {
    const event: SessionEvent = { ...base, kind: "router_decision", payload: {
      v: 1, decision_id: "decision", phase: "completed", action: "complete", trigger: { kind: "review", reference_id: "trigger" },
      source_conversation_id: "channel", router_agent_id: "router", router_conversation_id: "system-router",
      candidates: [], targets: [], reason: "产物已齐备", usage: null,
    } };
    const w = mount(TrajectoryInspector, { props: { row: row(event) } });
    expect(w.text()).toContain("阶段工作已完成，等待验收");
    await w.findAll("button").find((b) => b.text() === "查看调度轨迹")!.trigger("click");
    await w.findAll("button").find((b) => b.text() === "查看来源会话轨迹")!.trigger("click");
    expect(w.emitted("open-conversation")).toEqual([["system-router"], ["channel"]]);
    w.unmount();
  });

  it("shows real model identity, measured duration/usage and retains full requests in raw data only", async () => {
    const event: SessionEvent = { ...base, kind: "router_model_call", payload: {
      v: 1, call_id: "call", decision_id: "decision", phase: "finished", model_profile_id: "profile", provider: "mock", model: "real-model",
      max_tokens: 512, temperature: 0, started_at: base.created_at, duration_ms: 1234,
      messages: [{ role: "user", content: "原始调度上下文" }], output: "完整模型输出", status: "failed",
      usage: { prompt_tokens: 100, completion_tokens: 20, cached_tokens: 5 }, error: "输出无法解析，请重试",
    } };
    const r = row(event);
    expect(r.isError).toBe(true);
    expect(r.durationMs).toBe(1234);
    expect(r.tokens).toBe(120);
    const w = mount(TrajectoryInspector, { props: { row: r } });
    expect(w.text()).toContain("Router 模型调用失败");
    expect(w.text()).toContain("mock · real-model");
    expect(w.text()).toContain("1234 ms");
    expect(w.text()).not.toContain("原始调度上下文");
    await w.findAll("button").find((b) => b.text() === "原始数据")!.trigger("click");
    expect(w.text()).toContain("原始调度上下文");
    expect(w.text()).toContain("完整模型输出");
    w.unmount();
  });

  it("keeps original delegation identifiers and both navigation directions", async () => {
    const event: SessionEvent = { ...base, turn_id: "channel-request", kind: "router_request_submitted", payload: {
      v: 1, origin_conversation_id: "private", origin_agent_id: "caller", origin_turn_id: "original-turn", origin_tool_use_id: "tool-call",
      channel_conversation_id: "channel", channel_message_id: "channel-request",
    } };
    const r = row(event);
    expect(r.summary).toContain("协作任务转交");
    expect(r.turnKey).toBe("channel-request");
    const w = mount(TrajectoryInspector, { props: { row: r } });
    await w.findAll("button").find((b) => b.text() === "查看来源会话轨迹")!.trigger("click");
    await w.findAll("button").find((b) => b.text() === "查看项目协作轨迹")!.trigger("click");
    expect(w.emitted("open-conversation")).toEqual([["private"], ["channel"]]);
    w.unmount();
  });
});
