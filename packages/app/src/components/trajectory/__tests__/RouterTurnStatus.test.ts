import { afterEach, describe, expect, it } from "vitest";
import { mount, type VueWrapper } from "@vue/test-utils";
import TrajectoryTable from "../TrajectoryTable.vue";
import TrajectoryInspector from "../TrajectoryInspector.vue";
import { buildRows, type TurnHeaderRow } from "../../../composables/useTrajectory";
import { scopeTurnKeys } from "../../../composables/useProjectTrajectory";
import type { RouterDecisionPayload, SessionEvent } from "../../../types";

const wrappers: VueWrapper[] = [];
afterEach(() => wrappers.splice(0).forEach((wrapper) => wrapper.unmount()));
function keep<T extends VueWrapper>(wrapper: T): T { wrappers.push(wrapper); return wrapper; }
const base = { id: 1, seq: 1, session_id: "router-system", actor: "agent:router", turn_id: "request",
  message_id: null, created_at: "2026-11-14T12:00:00Z" };
function decision(patch: Partial<RouterDecisionPayload> = {}, seq = 1): SessionEvent {
  return { ...base, id: seq, seq, kind: "router_decision", payload: {
    v: 1, decision_id: "decision", phase: "planned", action: "assign", trigger: { kind: "message", reference_id: "request" },
    source_conversation_id: "channel", router_agent_id: "router", router_conversation_id: "router-system",
    candidates: [], targets: [], reason: "实际状态原因", usage: null, ...patch,
  } };
}
function rows(events: SessionEvent[]) {
  return buildRows(events, { collapsedTurns: new Set(), hiddenKinds: new Set(["channel"]), query: "", turnOffset: 0 });
}
function header(events: SessionEvent[]): TurnHeaderRow {
  const row = rows(events).find((r): r is TurnHeaderRow => r.type === "turn-header");
  if (!row) throw new Error("missing header");
  return row;
}
function table(row: TurnHeaderRow) {
  return keep(mount(TrajectoryTable, { props: { rows: [row], selectedSeq: null, selectedTurnKey: null,
    searching: false, searchQuery: "", hasMore: false, loadingEarlier: false } }));
}

describe("Router request terminal state in trajectory headers", () => {
  it.each([
    ["completed", "协作已结束，待验收"], ["blocked", "等待处理"], ["cancelled", "已停止"],
  ] as const)("workflow %s closes single-session and project headers without inventing turn_ended", async (phase, label) => {
    const events = [decision(), decision({ action: "workflow", phase }, 2)];
    const original = JSON.stringify(events);
    for (const stream of [events, scopeTurnKeys(events)]) {
      const h = header(stream);
      expect(h.router).toMatchObject({ state: phase, terminal: true, label });
      expect(h.ended).toBeNull();
      expect(h.roundCount).toBe(0);
      expect(h.toolCount).toBe(0);
      expect(h.errorCount).toBe(0);
      const w = table(h);
      expect(w.get(".th-term").text()).toBe(label);
      expect(w.get(".th-term").attributes("title")).toBe("实际状态原因");
      expect(w.find(".th-term-pending").exists()).toBe(false);
      expect(w.find('.th-usage[title="输入 / 输出 token"]').exists()).toBe(false);
      const inspector = keep(mount(TrajectoryInspector, { props: { row: h } }));
      expect(inspector.text()).toContain(label);
      expect(inspector.text()).toContain("实际状态原因");
      expect(inspector.text()).not.toContain("未记录 turn_ended");
      await inspector.findAll("button").find((button) => button.text() === "原始数据")!.trigger("click");
      expect(inspector.text()).toContain('"ended": null');
      expect(inspector.text()).toContain('"action": "workflow"');
    }
    expect(JSON.stringify(events)).toBe(original);
  });

  it.each([
    { action: "gate", phase: "completed", label: "未派发任务" },
    { action: "redirect", phase: "completed", label: "等待补充信息" },
    { action: "error", phase: "failed", label: "调度未完成" },
    { action: "assign", phase: "failed", label: "调度未完成" },
  ] as const)("initial $action/$phase with no targets is terminal", ({ action, phase, label }) => {
    const h = header([decision({ action, phase, reason: "Router 调度已停止；原消息保留。" })]);
    expect(h.router?.terminal).toBe(true);
    expect(table(h).get(".th-term").text()).toBe(label);
    // Existing initial cancellation facts use failed; do not guess a typed state from text.
    if (phase === "failed") expect(h.router?.state).toBe("failed");
    expect(h.router?.decision.reason).toContain("调度已停止");
  });

  it("planned, dispatched, partial failure and review decisions cannot close a running workflow", () => {
    const target = { agent_id: "worker", child_conversation_id: "child" };
    const review = { kind: "review" as const, reference_id: "request" };
    const ongoing: Partial<RouterDecisionPayload>[] = [
      { phase: "planned" }, { phase: "dispatched", targets: [target] },
      { phase: "failed", targets: [target] },
      { trigger: review, action: "complete", phase: "completed" },
      { trigger: review, action: "blocked", phase: "completed" },
      { trigger: review, action: "error", phase: "failed" },
    ];
    for (const payload of ongoing) {
      const h = header([decision(payload)]);
      expect(h.router).toMatchObject({ state: "running", terminal: false });
      expect(table(h).get(".th-term-pending").text()).toBe("进行中");
    }
  });

  it("an engine checkpoint survives late review and per-dispatch failure facts", () => {
    const h = header([
      decision({ action: "workflow", phase: "cancelled", reason: "你已停止此批任务" }),
      decision({ decision_id: "review", trigger: { kind: "review", reference_id: "request" }, action: "complete", phase: "completed" }, 2),
      decision({ action: "error", phase: "failed" }, 3),
      decision({ phase: "planned" }, 4),
    ]);
    expect(h.router).toMatchObject({ state: "cancelled", decision: { action: "workflow", reason: "你已停止此批任务" } });
  });

  it("project aggregation isolates identical request ids in different sessions", () => {
    const events = [decision({ action: "workflow", phase: "blocked" }),
      { ...decision(), id: 2, session_id: "other-channel" }];
    const headers = rows(scopeTurnKeys(events)).filter((r): r is TurnHeaderRow => r.type === "turn-header");
    expect(headers.map((h) => [h.turnKey, h.router?.state])).toEqual([
      ["router-system::request", "blocked"], ["other-channel::request", "running"],
    ]);
  });

  it("ordinary model rounds retain their exact reply count, termination and usage", () => {
    const ended = { termination: "stop", rounds: 3, usage: { prompt_tokens: 100, completion_tokens: 20, cached_tokens: 5 }, user_token_count: 10 };
    const h = header([
      { ...base, kind: "assistant_message", message_id: "answer", payload: { content: "结果", blocks: [], round: 0, continuation: false } },
      { ...base, id: 2, seq: 2, kind: "turn_ended", payload: ended },
    ]);
    expect(h.router).toBeNull();
    expect(h.ended).toEqual(ended);
    expect(h.roundCount).toBe(1);
    const w = table(h);
    expect(w.get(".th-term").text()).toBe("正常结束");
    expect(w.get('.th-usage[title="输入 / 输出 token"]').text()).toBe("↑100 ↓20");
    const inspector = keep(mount(TrajectoryInspector, { props: { row: h } }));
    expect(inspector.text()).toContain("正常结束（3 轮）");
    expect(inspector.text()).toContain("输入 100 · 输出 20 · 缓存 5");
  });
});
