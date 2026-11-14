import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { listen } from "@tauri-apps/api/event";
import { flushPromises, mount } from "@vue/test-utils";
import { bridge } from "../../api/bridge";
import type { MessageTurnPage } from "../../types";
import { useChatEvents } from "../useChatEvents";
import { useChatStore } from "../../stores/chat";
import RouterFailureNotice from "../../components/chat/RouterFailureNotice.vue";
import { useRouterFailureNotice } from "../useRouterFailureNotice";

const { routerPush } = vi.hoisted(() => ({ routerPush: vi.fn() }));
vi.mock("vue-router", () => ({ useRouter: () => ({ push: routerPush }) }));

const handlers = new Map<string, (event: { payload: unknown }) => void>();
let cleanup: () => void;
function emit(name: string, payload: unknown) { handlers.get(name)!({ payload }); }
function state(conversation_id: string, active: boolean) { emit("chat:router-state", { conversation_id, active }); }

beforeEach(async () => {
  setActivePinia(createPinia());
  handlers.clear();
  routerPush.mockClear();
  vi.mocked(listen).mockImplementation(async (name, handler) => {
    handlers.set(name, handler as (event: { payload: unknown }) => void);
    return () => { handlers.delete(name); };
  });
  const chat = useChatStore();
  chat.activeConvId = "channel";
  chat.conversations = [{ id: "channel", agent_id: "router", title: "频道", kind: "channel", router_mode: true,
    pinned: false, created_at: "2026-11-14 12:00:00", updated_at: "2026-11-14 12:00:00" }];
  vi.spyOn(chat, "loadMessages").mockResolvedValue();
  vi.spyOn(chat, "loadConversations").mockResolvedValue();
  cleanup = await useChatEvents();
});
afterEach(() => { cleanup(); useChatStore().clearSendTimeout(); vi.restoreAllMocks(); vi.useRealTimers(); });

describe("Router runtime events", () => {
  it.each(["channel", "background"])("failure for %s shows a nonblocking notice without changing chat runtime or draft", async (cid) => {
    const chat = useChatStore();
    state("channel", true);
    chat.draftText = "保留的新要求";
    chat.messages = [{ id: "report", conversation_id: "channel", role: "assistant", content: "已有结果",
      content_blocks: "[]", token_count: null, error: null, created_at: "2026-11-14 12:00:00", rowid: 1, model: null }];
    const freeze = vi.spyOn(chat, "freezeCurrentAssistant");
    const select = vi.spyOn(chat, "selectConversation").mockImplementation(() => {});
    const error = vi.spyOn(chat, "setConvError");
    const w = mount(RouterFailureNotice);
    try {
      emit("chat:router-failed", { conversation_id: cid, message: "协作未完成，任务上下文读取失败。请查看日志后重试。" });
      await flushPromises();
      expect(w.get('[role="status"]').attributes("aria-live")).toBe("polite");
      expect(w.text()).toContain("任务上下文读取失败");
      expect(chat.draftText).toBe("保留的新要求");
      expect(chat.messages.map((m) => m.content)).toEqual(["已有结果"]);
      expect(chat.routerActive).toBe(true);
      expect(chat.sending).toBe(true);
      expect(error).not.toHaveBeenCalled();
      expect(freeze).not.toHaveBeenCalled();
      expect(select).not.toHaveBeenCalled();
      const open = w.get(".failure-open");
      expect(open.element.tagName).toBe("BUTTON");
      await open.trigger("click");
      expect(select).toHaveBeenCalledExactlyOnceWith(cid);
      expect(routerPush).toHaveBeenCalledExactlyOnceWith({ name: "Home" });
      expect(w.find('[role="status"]').exists()).toBe(false);
      expect(chat.sending).toBe(true);
      state("channel", false);
      expect(chat.sending).toBe(false);
    } finally { w.unmount(); }
  });

  it("failure notice can be dismissed or expires, and event teardown clears it", async () => {
    vi.useFakeTimers();
    const w = mount(RouterFailureNotice);
    try {
      emit("chat:router-failed", { conversation_id: "channel", message: "检查日志后重试" });
      await flushPromises();
      await w.get('[aria-label="关闭协作提示"]').trigger("click");
      expect(useRouterFailureNotice().notice.value).toBeNull();
      emit("chat:router-failed", { conversation_id: "channel", message: "检查日志后重试" });
      vi.advanceTimersByTime(12_000);
      expect(useRouterFailureNotice().notice.value).toBeNull();
      emit("chat:router-failed", { conversation_id: "channel", message: "检查日志后重试" });
      cleanup();
      expect(useRouterFailureNotice().notice.value).toBeNull();
      expect(handlers.has("chat:router-failed")).toBe(false);
      expect(vi.getTimerCount()).toBe(0);
    } finally { w.unmount(); }
  });

  it("late message reload cannot erase a report from a newer reload of the same channel", async () => {
    const chat = useChatStore();
    vi.mocked(chat.loadMessages).mockRestore();
    let resolve!: (page: MessageTurnPage) => void;
    const oldPage = new Promise<MessageTurnPage>((done) => { resolve = done; });
    const report: MessageTurnPage = { rows: [{ id: "report", conversation_id: "channel", role: "assistant", content: "新任务回报",
      content_blocks: "[]", token_count: null, error: null, created_at: "2026-11-14 12:00:00", rowid: 1, model: null }],
      has_more: false, next_before_anchor_rowid: null };
    vi.spyOn(bridge.messages, "listByTurns").mockReturnValueOnce(oldPage).mockResolvedValueOnce(report);
    state("channel", true);
    emit("chat:router-report", { conversation_id: "channel", message_id: "report" });
    await flushPromises();
    expect(chat.messages[0]?.id).toBe("report");
    resolve({ rows: [], has_more: false, next_before_anchor_rowid: null });
    await flushPromises();
    expect(chat.messages[0]?.id).toBe("report");
    expect(chat.msgLoading).toBe(false);
  });
  it("uses an isolated busy bucket with heartbeat, no model placeholder or freeze", () => {
    const chat = useChatStore();
    chat.messages = [{ id: "old", conversation_id: "channel", role: "assistant", content: "历史结果",
      content_blocks: "[]", token_count: null, error: null, created_at: "2026-11-14 12:00:00", rowid: 1, model: null }];
    const freeze = vi.spyOn(chat, "freezeCurrentAssistant");
    const heartbeat = vi.spyOn(chat, "resetSendTimeout");
    chat.setConvError("channel", "修复配置后继续", "agent.config");
    state("channel", true);
    expect(chat.sending).toBe(true);
    expect(chat.routerActive).toBe(true);
    expect(chat.isConfigBlocked).toBe(false);
    expect(chat.turnFirstIdx).toBeNull();
    expect(chat.messages.map((m) => m.content)).toEqual(["历史结果"]);
    expect(chat.loadMessages).toHaveBeenCalledTimes(1);

    chat.advancePhase("channel", "chat:tool-auth-request", {});
    chat.draftText = "新输入草稿";
    state("channel", true);
    expect(chat.phaseOfConv("channel")?.phase).toBe("awaiting_approval");
    expect(chat.draftText).toBe("新输入草稿");
    expect(chat.loadMessages).toHaveBeenCalledTimes(1);
    expect(heartbeat).toHaveBeenCalledTimes(2);
    state("channel", false);
    expect(chat.sending).toBe(false);
    expect(chat.routerActive).toBe(false);
    expect(chat.loadMessages).toHaveBeenCalledTimes(2);
    expect(chat.lastFinishReason).toBeNull();
    expect(freeze).not.toHaveBeenCalled();
    expect(chat.messages[0].content).toBe("历史结果");
  });

  it("updates a background bucket without resetting the active model stream or its timeout", () => {
    const chat = useChatStore();
    const active = chat.ensureStream("channel");
    active.sending = true;
    active.streamingText = "普通模型流";
    chat.draftText = "保留草稿";
    state("other", true);
    expect(chat.streamOf("other")?.routerActive).toBe(true);
    const clearTimeout = vi.spyOn(chat, "clearSendTimeout");
    const resetTimeout = vi.spyOn(chat, "resetSendTimeout");
    state("other", false);
    expect(chat.streamOf("other")?.sending).toBe(false);
    expect(chat.sending).toBe(true);
    expect(chat.streamingText).toBe("普通模型流");
    expect(chat.routerActive).toBe(false);
    expect(chat.draftText).toBe("保留草稿");
    expect(chat.loadMessages).not.toHaveBeenCalled();
    expect(clearTimeout).not.toHaveBeenCalled();
    expect(resetTimeout).toHaveBeenCalledOnce();
  });

  it("ordinary @ model start takes over, a late Router end cannot clear its content", () => {
    const chat = useChatStore();
    state("channel", true);
    emit("chat:start", { conversation_id: "channel", user_message_id: "u", assistant_message_id: "a" });
    chat.ensureStream("channel").streamingText = "成员回答";
    const loadCount = vi.mocked(chat.loadMessages).mock.calls.length;
    state("channel", false);
    expect(chat.routerActive).toBe(false);
    expect(chat.sending).toBe(true);
    expect(chat.streamingText).toBe("成员回答");
    expect(chat.loadMessages).toHaveBeenCalledTimes(loadCount);
  });

  it("refreshes report messages and child relationships only for the viewed channel", () => {
    const chat = useChatStore();
    emit("chat:router-report", { conversation_id: "other", message_id: "m1" });
    expect(chat.loadMessages).not.toHaveBeenCalled();
    expect(chat.loadConversations).not.toHaveBeenCalled();
    emit("chat:router-report", { conversation_id: "channel", message_id: "m2" });
    expect(chat.loadMessages).toHaveBeenCalledExactlyOnceWith("channel");
    expect(chat.loadConversations).toHaveBeenCalledOnce();
    cleanup();
    expect(handlers.has("chat:router-state")).toBe(false);
    expect(handlers.has("chat:router-report")).toBe(false);
  });
});
