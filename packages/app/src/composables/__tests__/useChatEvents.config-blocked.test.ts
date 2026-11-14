import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { listen } from "@tauri-apps/api/event";
import { useChatEvents } from "../useChatEvents";
import { useChatStore } from "../../stores/chat";

const handlers = new Map<string, (event: { payload: unknown }) => void>();
const payload = {
  conversation_id: "c1",
  agent_id: "member-a",
  message: "Agent 配置加载失败：D:/config/member-a/agent.yaml（第 8 行）。消息已保存，请修复配置后继续。",
};
let cleanup: () => void;

beforeEach(async () => {
  setActivePinia(createPinia());
  handlers.clear();
  vi.mocked(listen).mockImplementation(async (name, handler) => {
    handlers.set(name, handler as (event: { payload: unknown }) => void);
    return () => { handlers.delete(name); };
  });
  cleanup = await useChatEvents();
});

afterEach(() => {
  cleanup();
  useChatStore().clearSendTimeout();
});

describe("configuration-blocked background turns", () => {
  it.each(["c1", "c2"])("retains the error without touching either stream when %s is active", (active) => {
    const chat = useChatStore();
    chat.activeConvId = active;
    for (const cid of ["c1", "c2"]) {
      const stream = chat.ensureStream(cid);
      stream.sending = true;
      stream.streamingText = `running ${cid}`;
      stream.sendingConvId = cid;
      stream.turnFirstIdx = 2;
      chat.advancePhase(cid, "chat:start", {});
    }
    chat.messages = [{
      id: "saved", conversation_id: active, role: "user", content: "已保存的消息",
      content_blocks: "[]", token_count: null, error: null, created_at: "", rowid: 1, model: null,
    }];
    chat.lastFailedSend = { content: "other retry", blocks: [] };
    chat.draftText = "new draft";
    chat.lastFinishReason = "stop";
    const streams = JSON.stringify([...chat.streams]);
    const messages = [...chat.messages];
    const lastFailed = chat.lastFailedSend;
    const effects = ["advancePhase", "freezeCurrentAssistant", "resetRoundStreaming", "clearSendTimeout", "clearTurnAnchors", "stopGeneration"] as const;
    const spies = effects.map((name) => vi.spyOn(chat, name));

    handlers.get("chat:config-blocked")!({ payload });

    expect(JSON.stringify([...chat.streams])).toBe(streams);
    expect(chat.messages).toEqual(messages);
    expect(chat.lastFailedSend).toBe(lastFailed);
    expect(chat.draftText).toBe("new draft");
    expect(chat.lastFinishReason).toBe("stop");
    for (const spy of spies) expect(spy).not.toHaveBeenCalled();
    expect(chat.lastErrors.get("c1")).toEqual({ message: payload.message, kind: "agent.config", agentId: "member-a" });
    expect(chat.configBlockedDraftCount).toBe(0);
    if (active === "c2") expect(chat.lastError).toBeNull();
    chat.activeConvId = "c1";
    expect(chat.lastError).toBe(payload.message);
    expect(chat.lastError).not.toContain("未发送");
    expect(chat.lastErrorAgentId).toBe("member-a");
    expect(chat.configBlockedDraftCount).toBe(0);
  });

  it("does not create a stream or a synthetic done expectation for an idle conversation", () => {
    const chat = useChatStore();
    chat.activeConvId = "c1";
    handlers.get("chat:config-blocked")!({ payload });
    expect(chat.streams.size).toBe(0);
    const freeze = vi.spyOn(chat, "freezeCurrentAssistant");
    handlers.get("chat:done")!({ payload: { conversation_id: "c1", message_id: "existing", finish_reason: "abort" } });
    expect(freeze).toHaveBeenCalledOnce();
    expect(chat.lastFinishReason).toBe("abort");
  });

  it("removes the new listener during cleanup", () => {
    expect(handlers.has("chat:config-blocked")).toBe(true);
    cleanup();
    expect(handlers.has("chat:config-blocked")).toBe(false);
  });

  it("keeps blocking after dismiss and clears only the conversation whose next turn actually starts", () => {
    const chat = useChatStore();
    chat.activeConvId = "c2";
    handlers.get("chat:config-blocked")!({ payload });
    handlers.get("chat:config-blocked")!({ payload: { ...payload, conversation_id: "c2" } });
    chat.clearConvError();
    expect(chat.lastError).toBeNull();
    expect(chat.isConfigBlocked).toBe(true);
    handlers.get("chat:start")!({ payload: { conversation_id: "c1", user_message_id: "u1", assistant_message_id: "a1" } });
    expect(chat.isConfigBlocked).toBe(true);
    chat.activeConvId = "c1";
    expect(chat.isConfigBlocked).toBe(false);
    chat.activeConvId = null;
    handlers.get("chat:start")!({ payload: { conversation_id: "c2", user_message_id: "u2", assistant_message_id: "a2" } });
    chat.activeConvId = "c2";
    expect(chat.isConfigBlocked).toBe(false);
  });
});
