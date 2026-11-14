import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import { listen } from "@tauri-apps/api/event";
import { bridge } from "../../../api/bridge";
import { useChatStore } from "../../../stores/chat";
import { initChannel, loadChannelNotices, useChannel } from "../../../composables/useChannel";
import { buildRows, countByFilterKey, specialOfEvent, type EventRow, type TurnHeaderRow } from "../../../composables/useTrajectory";
import { scopeTurnKeys } from "../../../composables/useProjectTrajectory";
import ChannelNotice from "../ChannelNotice.vue";
import ChannelElectionCard from "../ChannelElectionCard.vue";
import TrajectoryTable from "../../trajectory/TrajectoryTable.vue";
import TrajectoryInspector from "../../trajectory/TrajectoryInspector.vue";
import type { SessionEvent } from "../../../types";

const wrappers: VueWrapper[] = [];
let cleanup: (() => void) | undefined;
function keep<T extends VueWrapper>(w: T): T { wrappers.push(w); return w; }
const base = { session_id: "channel", actor: "system", turn_id: null, message_id: "old-request", created_at: "2026-11-14T12:00:00Z" };
function migrated(seq = 3): SessionEvent {
  return { ...base, id: seq, seq, kind: "channel_router_migrated", payload: {
    v: 1, from_mode: "legacy", to_mode: "router", migration_version: 66, project_id: "project",
    last_user_rowid: 42, history_policy: "preserve_without_replay",
  } };
}
function election(seq = 2): SessionEvent {
  return { ...base, id: seq, seq, turn_id: "election:old-request", kind: "channel_election", payload: { v: 1, phase: "started", result: null } };
}
function table(rows: ReturnType<typeof buildRows>) {
  return keep(mount(TrajectoryTable, { props: { rows, selectedSeq: null, selectedTurnKey: null,
    searching: false, searchQuery: "", hasMore: false, loadingEarlier: false } }));
}

beforeEach(() => {
  setActivePinia(createPinia());
  const chat = useChatStore();
  chat.conversations = [{ id: "channel", agent_id: "old-coordinator", kind: "channel", router_mode: false,
    title: "项目频道", pinned: false, project_id: "project", created_at: base.created_at, updated_at: base.created_at }];
  chat.activeConvId = "channel";
  vi.spyOn(bridge.trajectory, "listEvents").mockResolvedValue([]);
});
afterEach(() => {
  wrappers.splice(0).forEach((w) => w.unmount());
  cleanup?.(); cleanup = undefined;
  vi.restoreAllMocks();
});

describe("Router migration and legacy channel history", () => {
  it("loads the migration notice alongside unfinished election history without replaying anything", async () => {
    const events = [election(), migrated()];
    const snapshot = JSON.stringify(events);
    vi.mocked(bridge.trajectory.listEvents).mockResolvedValue(events);
    const send = vi.spyOn(useChatStore(), "sendMessage").mockResolvedValue();
    await loadChannelNotices("channel");
    const channel = useChannel();
    expect(channel.notices.value).toEqual([events[1]]);
    expect(channel.electionCards.value).toHaveLength(1);
    expect(channel.electionCards.value[0].result).toBeNull();
    const notice = keep(mount(ChannelNotice, { props: { event: channel.notices.value[0] } }));
    expect(notice.text()).toContain("已启用项目协作");
    expect(notice.text()).toContain("之前未完成的任务可引用后重新发送继续");
    expect(notice.find("button").exists()).toBe(false);
    const card = keep(mount(ChannelElectionCard, { props: { card: channel.electionCards.value[0] } }));
    expect(card.text()).toContain("旧版历史");
    expect(card.text()).toContain("未记录结果");
    expect(card.text()).toContain("未记录投票");
    expect(card.text()).not.toMatch(/进行中|投票中|已完成|全员弃权/);
    expect(send).not.toHaveBeenCalled();
    expect(JSON.stringify(events)).toBe(snapshot);
  });

  it("recognizes the appended migration event on the live notice bus", async () => {
    cleanup = await initChannel();
    await loadChannelNotices("channel");
    vi.mocked(bridge.trajectory.listEvents).mockResolvedValue([migrated()]);
    const registrations = vi.mocked(listen).mock.calls.filter(([name]) => name === "session:event-appended");
    registrations[registrations.length - 1][1]({ payload: { conversation_id: "channel", kind: "channel_router_migrated" } } as never);
    await flushPromises();
    expect(useChannel().notices.value.map((e) => e.kind)).toEqual(["channel_router_migrated"]);
  });

  it("keeps migration outside normal turns in session/project views and leaves missing historical endings intact", async () => {
    const events: SessionEvent[] = [
      { ...base, id: 1, seq: 1, turn_id: "old-request", kind: "user_message", payload: { content: "旧任务", blocks: [] } },
      election(), migrated(),
      { ...base, id: 4, seq: 4, turn_id: "new-request", message_id: "new-request", kind: "user_message", payload: { content: "新任务", blocks: [] } },
    ];
    const snapshot = JSON.stringify(events);
    expect(specialOfEvent(events[2])).toBe("channel-migration");
    expect(countByFilterKey(events).channel).toBe(2);
    for (const stream of [events, scopeTurnKeys(events)]) {
      const rows = buildRows(stream, { collapsedTurns: new Set(), hiddenKinds: new Set(), query: "", turnOffset: 0 });
      const headers = rows.filter((r): r is TurnHeaderRow => r.type === "turn-header");
      expect(headers.filter((h) => !h.special).map((h) => h.turnIndex)).toEqual([0, 1]);
      const history = headers[0];
      expect(history.ended).toBeNull();
      expect(history.legacyChannelHistory).toBe(true);
      expect(table([history]).text()).toContain("旧版历史 · 未记录结束");
      const migration = headers.find((h) => h.special === "channel-migration")!;
      expect(migration.turnId).toBeNull();
      expect(migration.ended).toBeNull();
      const w = table([migration]);
      expect(w.text()).toContain("频道升级");
      expect(w.find(".th-term").exists()).toBe(false);
      const inspector = keep(mount(TrajectoryInspector, { props: { row: migration } }));
      expect(inspector.text()).not.toMatch(/进行中|轮次统计|未记录 turn_ended|纪元前事件/);
      const migrationRow = rows.find((r): r is EventRow => r.type === "event" && r.event.kind === "channel_router_migrated")!;
      await inspector.setProps({ row: migrationRow });
      expect(inspector.text()).toContain("之前未完成的任务可引用后重新发送继续");
      expect(inspector.text()).toContain("old-request");
    }
    expect(JSON.stringify(events)).toBe(snapshot);
  });

  it("keeps neighboring null-turn coordinator/migration records separate and marks old facts in the inspector", () => {
    const old: SessionEvent = { ...base, id: 1, seq: 1, kind: "channel_coordinator", payload: { action: "removed", agent_id: "old" } };
    const rows = buildRows([old, migrated()], { collapsedTurns: new Set(), hiddenKinds: new Set(), query: "", turnOffset: 0 });
    const headers = rows.filter((r): r is TurnHeaderRow => r.type === "turn-header");
    expect(headers.map((h) => h.special)).toEqual(["coordinator", "channel-migration"]);
    const row = rows.find((r): r is EventRow => r.type === "event" && r.event.kind === "channel_coordinator")!;
    expect(row.summary).toContain("旧版历史");
    const inspector = keep(mount(TrajectoryInspector, { props: { row } }));
    expect(inspector.text()).toContain("不代表当前频道仍在选举或由统筹者执行");
    const notice = keep(mount(ChannelNotice, { props: { event: old } }));
    expect(notice.get(".channel-notice-history").text()).toBe("旧版历史");
  });

  it("preserves recorded election result and a real turn ending", () => {
    const result: SessionEvent = { ...election(), kind: "channel_election", payload: {
      phase: "result", result: { tally: [], winner_agent_id: null, tie_break: null },
    } };
    const ended: SessionEvent = { ...base, id: 3, seq: 3, turn_id: "old-request", kind: "turn_ended", payload: { termination: "stop", rounds: 0 } };
    const rows = buildRows([result, ended], { collapsedTurns: new Set(), hiddenKinds: new Set(), query: "", turnOffset: 0 });
    const header = rows.find((r): r is TurnHeaderRow => r.type === "turn-header")!;
    expect(header.ended).toEqual(ended.payload);
    expect(table([header]).text()).not.toContain("未记录结束");
    const card = keep(mount(ChannelElectionCard, { props: { card: {
      key: "old", createdAt: base.created_at, votes: [], result: result.payload.result!,
    } } }));
    expect(card.text()).toContain("旧版历史");
    expect(card.text()).toContain("全员弃权，统筹位空缺");
    expect(card.find(".election-head-status").exists()).toBe(false);
  });
});
